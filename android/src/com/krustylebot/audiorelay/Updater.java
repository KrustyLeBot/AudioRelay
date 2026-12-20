package com.krustylebot.audiorelay;

import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageInfo;
import android.content.pm.PackageInstaller;
import android.net.Uri;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;

/**
 * In-app update from the latest GitHub release. The APK is streamed straight
 * into an Android install session: no file is ever written, so there is
 * nothing to delete afterwards. Android only accepts an APK signed with the
 * same key as the installed app.
 */
final class Updater {
    static final String LATEST = "https://github.com/KrustyLeBot/AudioRelay/releases/latest";
    static final String APK = LATEST + "/download/AudioRelay.apk";

    interface Listener {
        /** Progress text for the button, called on the main thread. */
        void onState(String text, boolean busy);
    }

    private Updater() {}

    static int installedBuild(Context c) {
        try {
            PackageInfo pi = c.getPackageManager().getPackageInfo(c.getPackageName(), 0);
            return pi.versionCode;
        } catch (Exception e) {
            return 0;
        }
    }

    /** Build number of the latest release (0 when unknown). Network: call off the main thread. */
    static int latestBuild() {
        HttpURLConnection conn = null;
        try {
            conn = (HttpURLConnection) new URL(LATEST).openConnection();
            conn.setInstanceFollowRedirects(false);
            conn.setConnectTimeout(10_000);
            conn.setReadTimeout(10_000);
            conn.setRequestMethod("HEAD");
            String loc = conn.getHeaderField("Location");
            if (loc == null) {
                return 0;
            }
            String tag = loc.substring(loc.lastIndexOf('/') + 1);
            return Integer.parseInt(tag.replaceAll("[^0-9]", ""));
        } catch (Exception e) {
            return 0;
        } finally {
            if (conn != null) {
                conn.disconnect();
            }
        }
    }

    static boolean canInstall(Context c) {
        return c.getPackageManager().canRequestPackageInstalls();
    }

    /** Android's "install unknown apps" switch for this app. */
    static void openInstallPermission(Context c) {
        c.startActivity(new Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + c.getPackageName()))
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
    }

    /** Checks, downloads into an install session and asks Android to install. */
    static void run(Context ctx, Listener l) {
        Context c = ctx.getApplicationContext();
        Handler main = new Handler(Looper.getMainLooper());
        new Thread(() -> {
            int latest = latestBuild();
            int installed = installedBuild(c);
            if (latest == 0) {
                main.post(() -> l.onState("Mise à jour : GitHub injoignable", false));
                return;
            }
            if (latest <= installed) {
                main.post(() -> l.onState("À jour (build " + installed + ")", false));
                return;
            }
            PackageInstaller pi = c.getPackageManager().getPackageInstaller();
            int session = -1;
            HttpURLConnection conn = null;
            try {
                PackageInstaller.SessionParams params = new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
                params.setAppPackageName(c.getPackageName());
                session = pi.createSession(params);
                PackageInstaller.Session s = pi.openSession(session);
                conn = (HttpURLConnection) new URL(APK).openConnection();
                conn.setConnectTimeout(15_000);
                conn.setReadTimeout(30_000);
                if (conn.getResponseCode() != 200) {
                    throw new IOException("HTTP " + conn.getResponseCode());
                }
                long total = conn.getContentLengthLong();
                try (InputStream in = conn.getInputStream(); OutputStream out = s.openWrite("AudioRelay.apk", 0, total)) {
                    byte[] buf = new byte[64 * 1024];
                    long done = 0;
                    int lastPct = -1;
                    int n;
                    while ((n = in.read(buf)) > 0) {
                        out.write(buf, 0, n);
                        done += n;
                        int pct = total > 0 ? (int) (done * 100 / total) : -1;
                        if (pct != lastPct) {
                            lastPct = pct;
                            String t = "Téléchargement build " + latest + (pct >= 0 ? " : " + pct + " %" : "…");
                            main.post(() -> l.onState(t, true));
                        }
                    }
                    s.fsync(out);
                }
                Intent done = new Intent(c, UpdateReceiver.class);
                int flags = PendingIntent.FLAG_UPDATE_CURRENT | (android.os.Build.VERSION.SDK_INT >= 31 ? 0x02000000 /* FLAG_MUTABLE */ : 0);
                PendingIntent p = PendingIntent.getBroadcast(c, 1, done, flags);
                s.commit(p.getIntentSender());
                s.close();
                main.post(() -> l.onState("Installation du build " + latest + "…", true));
            } catch (Exception e) {
                if (session >= 0) {
                    try {
                        pi.abandonSession(session);
                    } catch (Exception ignored) {
                        // Already gone.
                    }
                }
                String msg = e.getMessage();
                main.post(() -> l.onState("Mise à jour impossible : " + msg, false));
            } finally {
                if (conn != null) {
                    conn.disconnect();
                }
            }
        }, "update").start();
    }
}
