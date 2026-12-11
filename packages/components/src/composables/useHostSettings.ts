import { computed, ref, toValue, watch, type MaybeRefOrGetter } from "vue"
import { useAsyncState } from "@vueuse/core"
import type { HostSettingKey, HostSettingsPatch, HostSettingsSnapshot } from "@deskfleet/client/settings"
import { usePlatformClient } from "./usePlatformClient.ts"

export function useHostSettings(options: { immediate?: boolean; enabled?: MaybeRefOrGetter<boolean> } = {}) {
  const client = usePlatformClient()
  const immediate = options.immediate ?? client.platform !== "web"
  const enabled = computed(() => options.enabled === undefined || toValue(options.enabled))
  const choosingKey = ref<HostSettingKey | null>(null)
  const chooseError = ref<string | null>(null)

  const { state: snapshot, isLoading, error: asyncError, executeImmediate } = useAsyncState(
    async (patch?: HostSettingsPatch): Promise<HostSettingsSnapshot | null> => patch
      ? client.settings.patchHostSettings(patch)
      : client.settings.getHostSettings(),
    null,
    { resetOnExecute: false, immediate },
  )

  // Mobile hosts expose host settings only while the embedded local daemon is running.
  if (client.platform === "web") {
    watch(enabled, (available) => {
      if (available && !snapshot.value && !isLoading.value) void executeImmediate()
    }, { immediate: true })
  }

  const busy = computed(() => isLoading.value || choosingKey.value !== null)
  const error = computed(() => {
    if (chooseError.value) return chooseError.value
    const reason = asyncError.value
    return reason instanceof Error ? reason.message : reason ? String(reason) : null
  })

  function reload() {
    chooseError.value = null
    return executeImmediate()
  }

  function patch(changes: HostSettingsPatch) {
    chooseError.value = null
    return executeImmediate(changes)
  }

  async function chooseDirectory(key: HostSettingKey): Promise<void> {
    if (busy.value) return
    choosingKey.value = key
    chooseError.value = null
    try {
      const selected = await client.settings.chooseHostSettingDirectory(key)
      if (selected !== null) {
        choosingKey.value = null
        await executeImmediate({ [key]: selected } as HostSettingsPatch)
      }
    } catch (reason) {
      chooseError.value = reason instanceof Error ? reason.message : String(reason)
    } finally {
      choosingKey.value = null
    }
  }

  return { snapshot, isLoading, choosingKey, busy, error, reload, patch, chooseDirectory }
}

export type HostSettingsState = ReturnType<typeof useHostSettings>
