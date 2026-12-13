import type { PluginListenerHandle } from "@capacitor/core"
import type { CentralApi, LocalEnrollment, LocalMachineStatus } from "@deskfleet/client/central"
import type {
  LocalAgentSettingsApi,
  LocalAgentState,
  LocalDaemonBackgroundMode,
  LocalDaemonControlApi,
} from "@deskfleet/client/local-agent"
import type { SettingsApi } from "@deskfleet/client/settings"
import {
  hostSettingsPatchSchema,
  hostSettingsSnapshotSchema,
  type HostSettingsPatch,
  type HostSettingsSnapshot,
} from "@deskfleet/protocol/host-settings"

export type PreparedEnrollment = LocalEnrollment & { identityToken: string }

export interface LocalDaemonBridgePlugin {
  localDaemonStatus(): Promise<LocalMachineStatus>
  localDaemonPrepareEnrollment(options: { serverUrl: string; teamId: string }): Promise<PreparedEnrollment>
  localDaemonEnroll(options: {
    serverUrl: string
    machineId: string
    teamId: string
    token: string
    originId: string
  }): Promise<LocalEnrollment>
  addListener?(
    eventName: "localDaemonLog",
    listenerFunc: (data: { chunk: string }) => void,
  ): Promise<PluginListenerHandle>
}

export interface LocalDaemonLifecycleBridgePlugin {
  localDaemonState(): Promise<LocalAgentState>
  localDaemonSetEnabled(options: { enabled: boolean }): Promise<LocalAgentState>
  localDaemonSetBackgroundMode?(options: { mode: LocalDaemonBackgroundMode }): Promise<LocalAgentState>
  localDaemonStart(): Promise<LocalAgentState>
  localDaemonLogs?(): Promise<{ output: string }>
  localDaemonRuntimeStats?(options?: { log?: boolean }): Promise<Record<string, unknown>>
  localDaemonSaveSnapshot?(options?: { stop?: boolean }): Promise<Record<string, unknown>>
  addListener?(
    eventName: "localDaemonState",
    listenerFunc: (state: LocalAgentState) => void,
  ): Promise<PluginListenerHandle>
  addListener?(
    eventName: "localDaemonLog",
    listenerFunc: (data: { chunk: string }) => void,
  ): Promise<PluginListenerHandle>
}

export interface LocalDaemonLifecycleBinding {
  settings: LocalAgentSettingsApi
  control: LocalDaemonControlApi
}

function normalizeLocalAgentState(raw: unknown): LocalAgentState {
  const record = isPlainRecord(raw) ? raw : {}
  const status = record.status
  const validStatus: LocalAgentState["status"] =
    status === "stopped" || status === "starting" || status === "running" || status === "stopping" || status === "error"
      ? status
      : "stopped"
  const error = typeof record.error === "string" && record.error.trim().length > 0 ? record.error : undefined
  const backgroundMode: LocalDaemonBackgroundMode | undefined =
    record.backgroundMode === "keep_online" || record.backgroundMode === "suspend_on_background"
      ? record.backgroundMode
      : undefined
  return {
    enabled: Boolean(record.enabled),
    status: validStatus,
    ...(backgroundMode ? { backgroundMode } : {}),
    ...(error ? { error } : {}),
  }
}

export function createCapacitorLocalDaemonControl(
  plugin: LocalDaemonLifecycleBridgePlugin,
): LocalDaemonLifecycleBinding {
  return {
    settings: {
      get: async () => normalizeLocalAgentState(await plugin.localDaemonState()),
      setLocalAgentEnabled: async enabled =>
        normalizeLocalAgentState(await plugin.localDaemonSetEnabled({ enabled })),
      ...(plugin.localDaemonSetBackgroundMode
        ? {
            setBackgroundMode: async (mode: LocalDaemonBackgroundMode) =>
              normalizeLocalAgentState(await plugin.localDaemonSetBackgroundMode!({ mode })),
          }
        : {}),
      onChanged(listener) {
        if (!plugin.addListener) return () => {}
        let active = true
        const handle = plugin.addListener("localDaemonState", state => {
          if (active) listener(normalizeLocalAgentState(state))
        })
        return () => {
          active = false
          void handle.then(item => item.remove()).catch(() => {})
        }
      },
    },
    control: {
      start: async () => normalizeLocalAgentState(await plugin.localDaemonStart()),
      recentOutput: async () => {
        if (!plugin.localDaemonLogs) return ""
        const result = await plugin.localDaemonLogs()
        return typeof result?.output === "string" ? result.output : ""
      },
      onOutput(listener) {
        if (!plugin.addListener) return () => {}
        let active = true
        const handle = plugin.addListener("localDaemonLog", ({ chunk }) => {
          if (active && typeof chunk === "string" && chunk.length > 0) listener(chunk)
        })
        return () => {
          active = false
          void handle.then(item => item.remove()).catch(() => {})
        }
      },
    },
  }
}

export interface LocalDaemonSettingsBridgePlugin {
  /** Runs `deskfleet-daemon settings <...args>` and returns its parsed JSON object output. */
  localDaemonSettings(options: { args: string[] }): Promise<Record<string, unknown>>
}

export interface LocalDaemonHostSettings {
  probeLocalDaemonSettings(): Promise<boolean>
  settings: Pick<SettingsApi, "getHostSettings" | "patchHostSettings">
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value)
}

/** Flatten a nested host settings patch into CLI `key=value` pairs. */
function hostSettingPatchEntries(patch: HostSettingsPatch): [string, string | number | boolean | null][] {
  const entries: [string, string | number | boolean | null][] = []
  const walk = (value: unknown, prefix: string): void => {
    if (isPlainRecord(value)) {
      for (const [key, child] of Object.entries(value)) walk(child, prefix ? `${prefix}.${key}` : key)
      return
    }
    entries.push([prefix, value as string | number | boolean | null])
  }
  walk(patch, "")
  return entries
}

/**
 * Exposes local daemon host settings (`remoteAgents`, `worktrees`, `terminal`) across mobile
 * hosts (Android & iOS unified `unkernel + V8` runtime) through the guest settings CLI.
 */
export function createLocalDaemonHostSettings(
  plugin: LocalDaemonSettingsBridgePlugin,
): LocalDaemonHostSettings {
  let inFlightProbe: Promise<boolean> | undefined

  const readSnapshot = async (): Promise<HostSettingsSnapshot> =>
    hostSettingsSnapshotSchema.parse(await plugin.localDaemonSettings({ args: ["get", "--snapshot"] }))

  return {
    probeLocalDaemonSettings(): Promise<boolean> {
      return (inFlightProbe ??= readSnapshot()
        .then(() => true)
        .catch(() => false)
        .finally(() => { inFlightProbe = undefined }))
    },
    settings: {
      getHostSettings: readSnapshot,
      async patchHostSettings(patch): Promise<HostSettingsSnapshot> {
        for (const [key, value] of hostSettingPatchEntries(hostSettingsPatchSchema.parse(patch))) {
          if (value === null) await plugin.localDaemonSettings({ args: ["reset", key] })
          else await plugin.localDaemonSettings({ args: ["set", key, String(value)] })
        }
        return readSnapshot()
      },
    },
  }
}

/**
 * Attach local-machine enrollment to a mobile CentralApi using the embedded
 * Linux runtime managed by the native Capacitor bridge (`unkernel + V8` on Android and iOS).
 */
export function attachLocalEnrollment(
  central: CentralApi,
  plugin: LocalDaemonBridgePlugin,
): void {
  const outputListeners = new Set<(chunk: string) => void>()
  const emitOutput = (chunk: string) => {
    if (!chunk) return
    for (const listener of outputListeners) listener(chunk)
  }

  const localEnrollment = (): Promise<LocalMachineStatus> => plugin.localDaemonStatus()

  const enrollLocal = async (teamId: string, name?: string): Promise<LocalEnrollment> => {
    const chosen = typeof name === "string" ? name.trim() : undefined
    if (name !== undefined && chosen === undefined) {
      throw new Error("Invalid machine name")
    }
    const logListener = await plugin.addListener?.("localDaemonLog", ({ chunk }) => emitOutput(chunk))
    try {
      emitOutput("\u001b[1;36m==> Checking local daemon status...\u001b[0m\n")
      const { serverUrl } = await central.status()
      const current = (await localEnrollment()).registrations.find(
        value => value.serverUrl === serverUrl && value.teamId === teamId,
      )
      if (current?.configured && !current.revoked) {
        emitOutput("\u001b[1;32m✓ Local daemon is already enrolled for this team.\u001b[0m\n")
        return current
      }
      const prepared = await plugin.localDaemonPrepareEnrollment({ serverUrl, teamId })
      const machineName = chosen || prepared.machineName
      emitOutput(`\u001b[1;36m==> Registering "${machineName}" with ${serverUrl}...\u001b[0m\n`)
      const result = await central.enrollHeadless(teamId, {
        name: machineName,
        originId: prepared.identity.originId,
        localMachineId: prepared.identity.machineId,
        identityToken: prepared.identityToken,
      })
      const enrolled = await plugin.localDaemonEnroll({
        serverUrl,
        machineId: result.machine.id,
        teamId,
        token: result.token,
        originId: prepared.identity.originId,
      })
      emitOutput("\u001b[1;32m✓ Connected to team.\u001b[0m\n")
      return enrolled
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error)
      emitOutput(`\u001b[1;31m✗ ${detail}\u001b[0m\n`)
      throw error
    } finally {
      await logListener?.remove().catch(() => {})
    }
  }

  central.localEnrollment = localEnrollment
  central.enrollLocal = enrollLocal
  central.onLocalEnrollmentOutput = listener => {
    outputListeners.add(listener)
    return () => { outputListeners.delete(listener) }
  }
}
