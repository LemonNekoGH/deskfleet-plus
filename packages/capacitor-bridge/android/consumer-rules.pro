# The combined libnsh.so owns NSH rendering and the DeskFleet viewer JNI.
-keep class com.longbridge.nsh.** { *; }
-keep class io.github.yet_another_ai.deskfleet.nativedesktop.RemoteDesktopControls {
    public void onControlsAction(java.lang.String);
}
-keep class io.github.yet_another_ai.deskfleet.nativedesktop.DeskFleetBridge {
    public void onViewerEvent(java.lang.String);
    public void onPortsEvent(java.lang.String);
    native <methods>;
}
-keep class io.github.yet_another_ai.deskfleet.nativedesktop.DeskFleetBridge$Companion {
    native <methods>;
}
-keep class io.github.yet_another_ai.deskfleet.nativedesktop.NativeClipboard {
    native <methods>;
}
-keep class io.github.yet_another_ai.deskfleet.nativedesktop.NativeClipboard$Companion {
    native <methods>;
}
-keep class io.github.yet_another_ai.deskfleet.nativedesktop.UnkernelV8Native {
    native <methods>;
}
-keep class io.github.yet_another_ai.deskfleet.nativedesktop.UnkernelV8Native$Companion {
    native <methods>;
}
-keep interface io.github.yet_another_ai.deskfleet.nativedesktop.UnkernelHostCallbacks { *; }
-keep class * implements io.github.yet_another_ai.deskfleet.nativedesktop.UnkernelHostCallbacks {
    public void onLog(java.lang.String);
    public void onStateChanged(java.lang.String);
    public java.lang.String beforeVmStart(boolean);
    public void afterVmStop();
    public java.lang.String resolveHostNetworkJson();
    public java.lang.String extraDaemonEnvJson();
    public java.lang.String stagedGuestFilesJson();
    public java.lang.String extraAptPackagesJson();
}
