package com.krustylebot.audiorelay;

import android.app.Activity;
import android.content.Intent;
import android.content.SharedPreferences;
import android.os.Bundle;

/**
 * Invisible screen Android opens when a USB audio device is plugged in:
 * starts the receiver and closes at once, so the app never has to be opened.
 * The service stops by itself when the headset is unplugged.
 */
public class UsbActivity extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        SharedPreferences p = Prefs.get(this);
        if (p.getBoolean(Prefs.AUTO_USB, true) && !RelayService.running) {
            if (p.getString(Prefs.PASSWORD, "").isEmpty()) {
                // Nothing can connect without a password: show the app.
                startActivity(new Intent(this, MainActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            } else {
                try {
                    startForegroundService(new Intent(this, RelayService.class).setAction(RelayService.ACTION_USB));
                } catch (RuntimeException e) {
                    startActivity(new Intent(this, MainActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                }
            }
        }
        finish();
    }
}
