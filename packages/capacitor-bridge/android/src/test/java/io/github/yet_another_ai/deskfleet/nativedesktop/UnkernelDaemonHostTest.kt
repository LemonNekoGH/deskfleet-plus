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
        var createdVmDir: String? = null
        var createdTrapHandler: Boolean = true
        var callbacks: UnkernelHostCallbacks? = null
        var running = false
        val executedCommands = mutableListOf<String>()
        var lastSettingsArgsJson: String? = null

        override fun create(
            vmDir: String,
            versionName: String,
            fallbackMachineName: String,
            physicalMemoryBytes: Long,
            enableTrapHandler: Boolean,
            guestImageBaseUrl: String?,
            daemonReleaseBaseUrl: String?,
            callbacks: UnkernelHostCallbacks,
        ): Long {
            this.createdVmDir = vmDir
            this.createdTrapHandler = enableTrapHandler
            this.callbacks = callbacks
            return 42L
        }

        override fun destroy(handle: Long) {
            running = false
        }

        override fun isRunning(handle: Long): Boolean = running
        override fun stateJson(handle: Long): String = """{"enabled":true,"status":"${if (running) "running" else "stopped"}"}"""
        override fun recentLogs(handle: Long): String = "boot ok\n"
        override fun autoStartIfEnabled(handle: Long) = Unit
        override fun setEnabled(handle: Long, enabled: Boolean): String {
            if (enabled) {
                callbacks?.beforeVmStart(true)
                running = true
            } else {
                running = false
                callbacks?.afterVmStop()
            }
            return stateJson(handle)
        }

        override fun start(handle: Long, interactive: Boolean): String {
            callbacks?.beforeVmStart(interactive)
            running = true
            return stateJson(handle)
        }

        override fun stop(handle: Long) {
            running = false
            callbacks?.afterVmStop()
        }

        override fun statusJson(handle: Long): String = """{"machineName":"Pixel","registrations":[]}"""
        override fun prepareEnrollment(handle: Long, serverUrl: String, teamId: String): String =
            """{"identityToken":"tok","machineName":"Pixel","identity":{"originId":"o1","machineId":"1"}}"""

        override fun enroll(
            handle: Long,
            serverUrl: String,
            machineId: String,
            teamId: String,
            token: String,
            originId: String,
        ): String = """{"configured":true,"machineId":"$machineId","teamId":"$teamId"}"""

        override fun settings(handle: Long, argsJson: String): String {
            lastSettingsArgsJson = argsJson
            return """{"remoteAgents":{},"worktrees":{}}"""
        }

        override fun execGuestJson(handle: Long, command: String, timeoutSecs: Int): String {
            executedCommands += command
            return JSONObject()
                .put("exitCode", 0)
                .put("output", "List of devices attached\n10.0.2.2:5555\tdevice\n")
                .toString()
        }

        override fun refreshCapabilities(handle: Long) = Unit
    }

    @Test
    fun initCleansLegacyProotDirectoriesAndConfiguresCallbacks() {
        val legacyLinux = File(filesDir, "linux/rootfs/bin").apply { mkdirs() }
        File(legacyLinux, "sh").writeText("legacy")
        val legacyCache = File(cacheDir, "deskfleet-proot").apply { mkdirs() }
        File(legacyCache, "debian.tar").writeText("legacy")

        val fake = FakeNativeRuntime()
        var serviceStarts = 0
        var serviceStops = 0
        val host = UnkernelDaemonHost(
            filesDir = filesDir,
            cacheDir = cacheDir,
            versionName = "0.25.0",
            fallbackMachineName = "Pixel 9",
            physicalMemoryBytes = 8L * 1024L * 1024L * 1024L,
            runtime = fake,
            assetOpener = EmbeddedAssetOpener { name ->
                if (name == UnkernelDaemonHost.EMBEDDED_SCRCPY_ASSET) {
                    ByteArrayInputStream("scrcpy-jar-bytes".toByteArray())
                } else {
                    null
                }
            },
            startKeepAliveService = { serviceStarts += 1 },
            stopKeepAliveService = { serviceStops += 1 },
            hostNetworkProvider = { """{"dns":["192.168.1.1"],"httpProxy":"http://192.168.1.2:7890"}""" },
        )

        assertFalse(File(filesDir, "linux").exists())
        assertFalse(File(cacheDir, "deskfleet-proot").exists())
        assertEquals(File(filesDir, "unkernel").absolutePath, fake.createdVmDir)
        assertFalse(fake.createdTrapHandler)

        val callbacks = requireNotNull(fake.callbacks)
        val env = JSONObject(callbacks.extraDaemonEnvJson())
        assertEquals(UnkernelDaemonHost.GUEST_SCRCPY_PATH, env.getString("DESKFLEET_ANDROID_SCRCPY_SERVER"))
        assertEquals(UnkernelDaemonHost.SCRCPY_VERSION, env.getString("DESKFLEET_ANDROID_SCRCPY_VERSION"))

        val apt = JSONArray(callbacks.extraAptPackagesJson())
        assertEquals(1, apt.length())
        assertEquals("adb", apt.getString(0))

        val staged = JSONArray(callbacks.stagedGuestFilesJson())
        assertEquals(1, staged.length())
        val jarEntry = staged.getJSONObject(0)
        assertEquals(UnkernelDaemonHost.GUEST_SCRCPY_PATH, jarEntry.getString("guestPath"))
        assertEquals(
            "scrcpy-jar-bytes",
            String(Base64.getDecoder().decode(jarEntry.getString("contentBase64"))),
        )

        val logs = mutableListOf<String>()
        val states = mutableListOf<String>()
        host.addLogListener { logs += it }
        host.addStateListener { states += it }
        callbacks.onLog("hello\n")
        callbacks.onStateChanged("""{"enabled":true,"status":"starting"}""")
        assertEquals(listOf("hello\n"), logs)
        assertEquals(listOf("""{"enabled":true,"status":"starting"}"""), states)

        host.setEnabled(true)
        assertEquals(1, serviceStarts)
        assertTrue(host.isRunning())
        assertTrue(host.isAdbAvailable())

        val adbRes = host.runAdb("connect", "10.0.2.2:5555")
        assertEquals(0, adbRes.exitCode)
        assertTrue(adbRes.stdout.contains("10.0.2.2:5555"))
        assertEquals("/usr/bin/adb 'connect' '10.0.2.2:5555'", fake.executedCommands.last())

        host.settings(listOf("set", "remoteAgents.allowRead", "true"))
        assertEquals("""["set","remoteAgents.allowRead","true"]""", fake.lastSettingsArgsJson)

        host.setEnabled(false)
        assertEquals(1, serviceStops)
        assertFalse(host.isRunning())
    }
}
