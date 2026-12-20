package com.krustylebot.audiorelay;

/** Bindings to libaudiorelay.so (crates/android). */
final class Native {
    static {
        System.loadLibrary("audiorelay");
    }

    private Native() {}

    /** Starts the network and audio engine. Empty password = PCs are refused. */
    static native boolean start(String password, String name, int port, int packetUs, int coveragePermille);

    static native void stop();

    /** Output / input AudioDeviceInfo ids (0 = default output, no microphone). */
    static native void setDevices(int outId, int inId, String outName, String inName);

    /** link: 0 unknown, 1 Ethernet, 2 Wi-Fi. dbm 0 = unknown, quality 255 = unknown. */
    static native void setNetwork(int link, int dbm, int quality);

    static native void log(String message);

    /** Multi-line French status text for the screen. */
    static native String status();

    /** Latency of the best connected PC in µs (0 = none), -1 when stopped. */
    static native int latencyUs();

    static native int clients();

    static native String version();

    static native int build();
}
