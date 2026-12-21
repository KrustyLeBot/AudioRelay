package com.krustylebot.audiorelay;

import android.content.Context;
import android.content.SharedPreferences;

final class Prefs {
    static final String PASSWORD = "password";
    static final String NAME = "name";
    static final String PACKET_US = "packet_us";
    static final String RUNNING = "running";
    static final String OUTPUT_INDEX = "output_index";
    static final String KEEP_SCREEN = "keep_screen";
    static final String LOW_LATENCY = "low_latency";
    /** Start when a USB headset is plugged in, stop when it is unplugged. */
    static final String AUTO_USB = "auto_usb";
    static final String DEFAULT_NAME = "audiorelay-android";

    private Prefs() {}

    static SharedPreferences get(Context c) {
        return c.getSharedPreferences("audiorelay", Context.MODE_PRIVATE);
    }
}
