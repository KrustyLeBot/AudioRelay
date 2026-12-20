package com.krustylebot.audiorelay;

import android.content.Context;
import android.media.AudioDeviceInfo;
import android.media.AudioManager;

import java.util.ArrayList;
import java.util.List;

/** Picks the USB headset output and microphone. */
final class Devices {
    static final class Choice {
        int outId;
        int inId;
        String outName = "sortie par défaut du téléphone (aucun casque USB)";
        String inName = "";
        int outCount;
        int outIndex;
    }

    private Devices() {}

    static boolean isUsb(AudioDeviceInfo d) {
        int t = d.getType();
        return t == AudioDeviceInfo.TYPE_USB_HEADSET || t == AudioDeviceInfo.TYPE_USB_DEVICE || t == AudioDeviceInfo.TYPE_USB_ACCESSORY;
    }

    static String label(AudioDeviceInfo d) {
        CharSequence n = d.getProductName();
        String name = n != null && n.length() > 0 ? n.toString() : "USB";
        StringBuilder ch = new StringBuilder();
        for (int c : d.getChannelCounts()) {
            if (ch.length() > 0) ch.append('/');
            ch.append(c);
        }
        return name + " (id " + d.getId() + (ch.length() > 0 ? ", canaux " + ch : "") + ")";
    }

    /** USB outputs, stereo-capable ones first (the Game side of a dongle). */
    static List<AudioDeviceInfo> usbOutputs(AudioManager am) {
        List<AudioDeviceInfo> stereo = new ArrayList<>();
        List<AudioDeviceInfo> other = new ArrayList<>();
        for (AudioDeviceInfo d : am.getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
            if (!isUsb(d)) continue;
            boolean st = d.getChannelCounts().length == 0;
            for (int c : d.getChannelCounts()) {
                if (c >= 2) st = true;
            }
            (st ? stereo : other).add(d);
        }
        stereo.addAll(other);
        return stereo;
    }

    static Choice choose(Context ctx) {
        AudioManager am = (AudioManager) ctx.getSystemService(Context.AUDIO_SERVICE);
        Choice c = new Choice();
        List<AudioDeviceInfo> outs = usbOutputs(am);
        c.outCount = outs.size();
        if (!outs.isEmpty()) {
            int idx = Prefs.get(ctx).getInt(Prefs.OUTPUT_INDEX, 0) % outs.size();
            AudioDeviceInfo d = outs.get(idx);
            c.outIndex = idx;
            c.outId = d.getId();
            c.outName = label(d);
        }
        boolean mic = ctx.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) == android.content.pm.PackageManager.PERMISSION_GRANTED;
        for (AudioDeviceInfo d : am.getDevices(AudioManager.GET_DEVICES_INPUTS)) {
            if (mic && isUsb(d)) {
                c.inId = d.getId();
                c.inName = label(d);
                break;
            }
        }
        return c;
    }
}
