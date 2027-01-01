package com.krustylebot.audiorelay;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;
import android.media.AudioDeviceCallback;
import android.media.AudioDeviceInfo;
import android.media.AudioManager;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.nsd.NsdManager;
import android.net.nsd.NsdServiceInfo;
import android.net.wifi.WifiInfo;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;

import java.util.ArrayList;
import java.util.List;

/**
 * Foreground service that keeps the receiver running with the screen off:
 * native engine, wake and Wi-Fi locks, headset hotplug, mDNS announcement
 * and the notification showing the latency.
 */
public class RelayService extends Service {
    static final String ACTION_STOP = "com.krustylebot.audiorelay.STOP";
    /** Started by plugging the USB headset in. */
    static final String ACTION_USB = "com.krustylebot.audiorelay.USB";
    static final String ACTION_DEVICES = "com.krustylebot.audiorelay.DEVICES";
    static final String CHANNEL = "relay";
    static final int PORT = 47800;
    static volatile boolean running;

    private final Handler handler = new Handler(Looper.getMainLooper());
    private PowerManager.WakeLock wakeLock;
    private WifiManager.WifiLock wifiLock;
    private NsdManager nsd;
    private NsdManager.RegistrationListener nsdListener;
    private AudioManager audio;
    private String lastText = "";
    private String lastDevices = "";
    private String lastBand = "";
    /** Wi-Fi band and channel, for the screen. */
    static volatile String band = "";

    private final AudioDeviceCallback deviceCallback = new AudioDeviceCallback() {
        @Override
        public void onAudioDevicesAdded(AudioDeviceInfo[] added) {
            applyDevices();
        }

        @Override
        public void onAudioDevicesRemoved(AudioDeviceInfo[] removed) {
            boolean usb = false;
            for (AudioDeviceInfo d : removed) {
                usb |= Devices.isUsb(d);
            }
            if (usb && Devices.usbOutputs(audio).isEmpty() && Prefs.get(RelayService.this).getBoolean(Prefs.AUTO_USB, true)) {
                Native.log("Casque USB débranché : arrêt automatique");
                Prefs.get(RelayService.this).edit().putBoolean(Prefs.RUNNING, false).apply();
                stopSelf();
                return;
            }
            applyDevices();
        }
    };

    private final Runnable tick = new Runnable() {
        @Override
        public void run() {
            updateNetwork();
            updateNotification();
            handler.postDelayed(this, 1000);
        }
    };

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String action = intent != null ? intent.getAction() : null;
        if (ACTION_STOP.equals(action)) {
            Prefs.get(this).edit().putBoolean(Prefs.RUNNING, false).apply();
            stopSelf();
            return START_NOT_STICKY;
        }
        if (ACTION_DEVICES.equals(action) && running) {
            lastDevices = "";
            applyDevices();
            return START_STICKY;
        }
        if (running) {
            return START_STICKY;
        }
        try {
            startForegroundCompat();
        } catch (RuntimeException e) {
            // Android may refuse the microphone to a service it restarts in the
            // background. Wait for the next start rather than crash the app.
            Native.log("Démarrage refusé par Android : " + e.getMessage());
            stopSelf();
            return START_NOT_STICKY;
        }
        SharedPreferences p = Prefs.get(this);
        PowerManager pm = (PowerManager) getSystemService(Context.POWER_SERVICE);
        wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "AudioRelay:relay");
        wakeLock.acquire();
        WifiManager wm = (WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
        int mode = Build.VERSION.SDK_INT >= 29 ? WifiManager.WIFI_MODE_FULL_LOW_LATENCY : WifiManager.WIFI_MODE_FULL_HIGH_PERF;
        wifiLock = wm.createWifiLock(mode, "AudioRelay:wifi");
        wifiLock.acquire();
        audio = (AudioManager) getSystemService(Context.AUDIO_SERVICE);
        audio.registerAudioDeviceCallback(deviceCallback, handler);
        applyDevices();
        String name = p.getString(Prefs.NAME, Prefs.DEFAULT_NAME);
        int coverage = p.getBoolean(Prefs.LOW_LATENCY, false) ? 950 : 990;
        if (!Native.start(p.getString(Prefs.PASSWORD, ""), name, PORT, p.getInt(Prefs.PACKET_US, 2500), coverage)) {
            stopSelf();
            return START_NOT_STICKY;
        }
        running = true;
        if (ACTION_USB.equals(action)) {
            Native.log("Casque USB branché : démarrage automatique");
        }
        p.edit().putBoolean(Prefs.RUNNING, true).apply();
        registerNsd(name);
        handler.post(tick);
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        handler.removeCallbacks(tick);
        if (audio != null) {
            audio.unregisterAudioDeviceCallback(deviceCallback);
        }
        if (nsd != null && nsdListener != null) {
            try {
                nsd.unregisterService(nsdListener);
            } catch (RuntimeException ignored) {
            }
        }
        if (running) {
            Native.stop();
        }
        running = false;
        if (wifiLock != null && wifiLock.isHeld()) {
            wifiLock.release();
        }
        if (wakeLock != null && wakeLock.isHeld()) {
            wakeLock.release();
        }
        super.onDestroy();
    }

    private void startForegroundCompat() {
        NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
        NotificationChannel ch = new NotificationChannel(CHANNEL, "AudioRelay", NotificationManager.IMPORTANCE_LOW);
        ch.setShowBadge(false);
        nm.createNotificationChannel(ch);
        Notification n = buildNotification("Démarrage…");
        if (Build.VERSION.SDK_INT >= 29) {
            int type = ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK;
            if (checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) {
                type |= ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE;
            }
            startForeground(1, n, type);
        } else {
            startForeground(1, n);
        }
    }

    private Notification buildNotification(String text) {
        Intent open = new Intent(this, MainActivity.class);
        PendingIntent pi = PendingIntent.getActivity(this, 0, open, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Intent stop = new Intent(this, RelayService.class).setAction(ACTION_STOP);
        PendingIntent ps = PendingIntent.getService(this, 1, stop, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        int icon = getResources().getIdentifier("ic_stat", "drawable", getPackageName());
        return new Notification.Builder(this, CHANNEL)
                .setSmallIcon(icon != 0 ? icon : android.R.drawable.ic_media_play)
                .setContentTitle("AudioRelay")
                .setContentText(text)
                .setContentIntent(pi)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .addAction(new Notification.Action.Builder(null, "Arrêter", ps).build())
                .build();
    }

    private void updateNotification() {
        String text = AudioRelay.status();
        if (!text.equals(lastText)) {
            lastText = text;
            NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
            nm.notify(1, buildNotification(text));
        }
    }

    @SuppressWarnings("deprecation")
    private void updateNetwork() {
        ConnectivityManager cm = (ConnectivityManager) getSystemService(Context.CONNECTIVITY_SERVICE);
        Network net = cm.getActiveNetwork();
        NetworkCapabilities caps = net != null ? cm.getNetworkCapabilities(net) : null;
        int link = 0;
        int dbm = 0;
        int quality = 255;
        if (caps != null && caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) {
            link = 1;
        } else if (caps != null && caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
            link = 2;
            WifiManager wm = (WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
            WifiInfo info = wm.getConnectionInfo();
            if (info != null && info.getRssi() > -127 && info.getRssi() < 0) {
                dbm = info.getRssi();
                quality = Math.max(0, Math.min(100, 2 * (dbm + 100)));
            }
            if (info != null && info.getFrequency() > 0) {
                int f = info.getFrequency();
                String b = f < 3000 ? "2,4 GHz" : f < 5925 ? "5 GHz" : "6 GHz";
                String text = "Wi-Fi " + b + " (" + f + " MHz, " + info.getLinkSpeed() + " Mb/s)";
                band = text;
                if (!b.equals(lastBand)) {
                    lastBand = b;
                    Native.log(text + (f < 3000 ? " : même bande que le dongle du casque, passez en 5 GHz si possible" : ""));
                }
            }
        }
        Native.setNetwork(link, dbm, quality);
    }

    private void applyDevices() {
        Devices.Choice c = Devices.choose(this);
        String key = c.outId + "/" + c.inId;
        if (key.equals(lastDevices)) {
            return;
        }
        lastDevices = key;
        Native.log("Périphériques : sortie " + c.outName + ", micro " + (c.inId > 0 ? c.inName : "aucun"));
        Native.setDevices(c.outId, c.inId, c.outName, c.inName);
        maxVolume();
    }

    /** The PC applies the Windows volume: media volume stays at maximum here. */
    private void maxVolume() {
        if (audio == null) {
            return;
        }
        try {
            int max = audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC);
            if (audio.getStreamVolume(AudioManager.STREAM_MUSIC) != max) {
                audio.setStreamVolume(AudioManager.STREAM_MUSIC, max, 0);
                Native.log("Volume média mis à 100 %");
            }
        } catch (RuntimeException e) {
            Native.log("Volume média : " + e.getMessage());
        }
    }

    private void registerNsd(String name) {
        try {
            nsd = (NsdManager) getSystemService(Context.NSD_SERVICE);
            NsdServiceInfo info = new NsdServiceInfo();
            info.setServiceName(name);
            info.setServiceType("_audiorelay._udp");
            info.setPort(PORT);
            info.setAttribute("proto", "1");
            info.setAttribute("build", Integer.toString(Native.build()));
            nsdListener = new NsdManager.RegistrationListener() {
                @Override
                public void onRegistrationFailed(NsdServiceInfo s, int err) {
                    Native.log("Annonce mDNS impossible (" + err + "), balise broadcast seule");
                }

                @Override
                public void onUnregistrationFailed(NsdServiceInfo s, int err) {}

                @Override
                public void onServiceRegistered(NsdServiceInfo s) {}

                @Override
                public void onServiceUnregistered(NsdServiceInfo s) {}
            };
            nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, nsdListener);
        } catch (RuntimeException e) {
            Native.log("mDNS indisponible : " + e.getMessage());
        }
    }

    /** All USB outputs, for the screen and the "change output" button. */
    static List<String> describeUsb(Context ctx) {
        List<String> out = new ArrayList<>();
        AudioManager am = (AudioManager) ctx.getSystemService(Context.AUDIO_SERVICE);
        for (AudioDeviceInfo d : am.getDevices(AudioManager.GET_DEVICES_OUTPUTS | AudioManager.GET_DEVICES_INPUTS)) {
            if (Devices.isUsb(d)) {
                out.add((d.isSink() ? "sortie" : "entrée") + " " + Devices.label(d));
            }
        }
        return out;
    }
}
