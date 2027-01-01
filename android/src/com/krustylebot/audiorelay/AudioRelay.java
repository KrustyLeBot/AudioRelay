package com.krustylebot.audiorelay;

import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;

import java.util.Locale;

/**
 * Entry point for another app that embeds the receiver (AudioRelay.aar).
 * Everything stays off until {@link #setEnabled}: the library adds no launcher
 * icon, and plugging a headset in does nothing.
 */
public final class AudioRelay {
    private static final String STANDALONE = "com.krustylebot.audiorelay";

    private AudioRelay() {}

    /** True inside another app, which then handles the updates. */
    static boolean embedded(Context c) {
        return !STANDALONE.equals(c.getPackageName());
    }

    /**
     * On: plugging a USB headset in starts the receiver. Off: nothing runs and
     * nothing reacts to the headset. Android remembers it across restarts.
     */
    public static void setEnabled(Context c, boolean on) {
        c.getPackageManager().setComponentEnabledSetting(
                new ComponentName(c, UsbActivity.class),
                on ? PackageManager.COMPONENT_ENABLED_STATE_ENABLED : PackageManager.COMPONENT_ENABLED_STATE_DISABLED,
                PackageManager.DONT_KILL_APP);
        if (!on) {
            Prefs.get(c).edit().putBoolean(Prefs.RUNNING, false).apply();
            c.stopService(new Intent(c, RelayService.class));
        }
    }

    public static boolean isEnabled(Context c) {
        return c.getPackageManager().getComponentEnabledSetting(new ComponentName(c, UsbActivity.class))
                == PackageManager.COMPONENT_ENABLED_STATE_ENABLED;
    }

    /** Whether the receiver runs right now. */
    public static boolean isRunning() {
        return RelayService.running;
    }

    /** Without a password the PCs are refused; it is chosen on AudioRelay's own screen. */
    public static boolean hasPassword(Context c) {
        return !Prefs.get(c).getString(Prefs.PASSWORD, "").isEmpty();
    }

    /** One French line about the current state. Cheap, can be polled. */
    public static String status() {
        // Native is only touched while running: reading it loads the library.
        if (!RelayService.running) {
            return "Arrêté";
        }
        int lat = Native.latencyUs();
        int clients = Native.clients();
        if (clients == 0) {
            return "En attente d'un PC";
        }
        return lat > 0 ? String.format(Locale.FRANCE, "%.0f ms · %d PC", lat / 1000.0, clients) : clients + " PC connecté(s)";
    }

    /** AudioRelay's own screen: start/stop, password, settings and statistics. Only offer it while enabled. */
    public static void openScreen(Context c) {
        c.startActivity(new Intent(c, MainActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
    }
}
