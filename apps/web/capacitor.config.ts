import type { CapacitorConfig } from "@yet-another-ai/cap-cli"
import { KeyboardResize } from "@capacitor/keyboard"
import { env } from "node:process"

const serverURL = env.CAPACITOR_DEV_SERVER_URL
const isCleartext = serverURL?.startsWith("http://") ?? false
const releaseType = env.ANDROID_RELEASE_TYPE === "APK" ? "APK" : env.ANDROID_RELEASE_TYPE === "AAB" ? "AAB" : undefined
const ohosReleaseType = env.OHOS_RELEASE_TYPE === "APP" ? "APP" : env.OHOS_RELEASE_TYPE === "HAP" ? "HAP" : undefined
const signingType = env.ANDROID_SIGNING_TYPE === "apksigner"
  ? "apksigner"
  : env.ANDROID_SIGNING_TYPE === "jarsigner"
    ? "jarsigner"
    : releaseType === "APK"
      ? "apksigner"
      : undefined

const isRelease = env.DESKFLEET_ANDROID_RELEASE === "1" || env.DESKFLEET_IOS_RELEASE === "1"
const appId = env.DESKFLEET_IOS_APP_ID ?? (isRelease ? "moe.remon.deskfleet.plus" : "moe.remon.deskfleet.plus.debug")
const appName = env.DESKFLEET_IOS_DISPLAY_NAME ?? (isRelease ? "DeskFleet+" : "DeskFleet+ Debug")

const config: CapacitorConfig = {
  appId,
  appName,
  webDir: "dist",
  server: serverURL
    ? {
        url: serverURL,
        cleartext: isCleartext,
      }
    : undefined,
  android: {
    buildOptions: {
      keystorePath: env.ANDROID_KEYSTORE_PATH,
      keystorePassword: env.ANDROID_KEYSTORE_PASSWORD,
      keystoreAlias: env.ANDROID_KEY_ALIAS,
      keystoreAliasPassword: env.ANDROID_KEY_PASSWORD,
      releaseType,
      signingType,
    },
  },
  ohos: {
    buildOptions: {
      releaseType: ohosReleaseType,
    },
  },
  plugins: {
    CapacitorHttp: {
      enabled: true,
    },
    CapacitorShareTarget: {
      appGroupId: `group.${appId}`,
    },
    Keyboard: {
      resize: KeyboardResize.None,
    },
    PushNotifications: {
      presentationOptions: ["badge", "sound", "alert"],
    },
    SystemBars: {
      initialViewportFitValueHint: "cover",
    },
  },
  experimental: {
    ios: {
      spm: {
        swiftToolsVersion: "6.0",
      },
    },
  },
}

export default config
