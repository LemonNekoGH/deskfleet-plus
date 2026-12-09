import type { CapacitorConfig } from "@capacitor/cli"
import { KeyboardResize } from "@capacitor/keyboard"
import { env } from "node:process"

const serverURL = env.CAPACITOR_DEV_SERVER_URL
const isCleartext = serverURL?.startsWith("http://") ?? false
const releaseType = env.ANDROID_RELEASE_TYPE === "APK" ? "APK" : env.ANDROID_RELEASE_TYPE === "AAB" ? "AAB" : undefined
const signingType = env.ANDROID_SIGNING_TYPE === "apksigner"
  ? "apksigner"
  : env.ANDROID_SIGNING_TYPE === "jarsigner"
    ? "jarsigner"
    : releaseType === "APK"
      ? "apksigner"
      : undefined

const isRelease = env.DESKFLEET_ANDROID_RELEASE === "1" || env.DESKFLEET_IOS_RELEASE === "1"
const appId = isRelease ? "moe.remon.deskfleet.plus" : "moe.remon.deskfleet.plus.debug"
const appName = isRelease ? "DeskFleet Plus" : "DeskFleet Plus Debug"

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
  plugins: {
    CapacitorHttp: {
      enabled: true,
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
