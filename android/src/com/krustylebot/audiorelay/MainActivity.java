package com.krustylebot.audiorelay;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.graphics.Insets;
import android.graphics.Typeface;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.PowerManager;
import android.provider.Settings;
import android.text.InputType;
import android.util.TypedValue;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.CheckBox;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import java.util.ArrayList;
import java.util.List;
import java.util.Locale;

/** Main screen: start/stop, password, output choice and live statistics. */
public class MainActivity extends Activity {
    static final String RELEASE_URL = "https://github.com/KrustyLeBot/AudioRelay/releases/latest/download/AudioRelay.apk";

    private final Handler handler = new Handler(Looper.getMainLooper());
    private TextView headline;
    private TextView status;
    private TextView passwordState;
    private TextView devices;
    private Button toggle;
    private Button output;

    private final Runnable refresh = new Runnable() {
        @Override
        public void run() {
            update();
            handler.postDelayed(this, 500);
        }
    };

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        SharedPreferences p = Prefs.get(this);
        int pad = dp(16);

        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setPadding(pad, pad, pad, pad);

        TextView title = new TextView(this);
        title.setText("AudioRelay");
        title.setTextSize(TypedValue.COMPLEX_UNIT_SP, 26);
        title.setTypeface(Typeface.DEFAULT_BOLD);
        root.addView(title);

        TextView sub = new TextView(this);
        sub.setText("Récepteur pour casque USB : branchez le dongle sur le téléphone (adaptateur OTG), puis lancez AudioRelay sur le PC.\nVersion " + Native.version());
        root.addView(sub);

        headline = new TextView(this);
        headline.setTextSize(TypedValue.COMPLEX_UNIT_SP, 20);
        headline.setPadding(0, pad, 0, pad / 2);
        root.addView(headline);

        toggle = new Button(this);
        toggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                if (RelayService.running) {
                    startService(new Intent(MainActivity.this, RelayService.class).setAction(RelayService.ACTION_STOP));
                } else {
                    startRelay();
                }
            }
        });
        root.addView(toggle);

        passwordState = new TextView(this);
        passwordState.setPadding(0, pad, 0, 0);
        root.addView(passwordState);
        Button pw = new Button(this);
        pw.setText("Choisir le mot de passe");
        pw.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                askPassword();
            }
        });
        root.addView(pw);

        devices = new TextView(this);
        devices.setPadding(0, pad, 0, 0);
        root.addView(devices);
        output = new Button(this);
        output.setText("Changer de sortie USB");
        output.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                SharedPreferences sp = Prefs.get(MainActivity.this);
                sp.edit().putInt(Prefs.OUTPUT_INDEX, sp.getInt(Prefs.OUTPUT_INDEX, 0) + 1).apply();
                if (RelayService.running) {
                    startService(new Intent(MainActivity.this, RelayService.class).setAction(RelayService.ACTION_DEVICES));
                }
                update();
            }
        });
        root.addView(output);

        CheckBox screen = new CheckBox(this);
        screen.setText("Garder l'écran allumé (Wi-Fi basse latence plus fiable)");
        screen.setChecked(p.getBoolean(Prefs.KEEP_SCREEN, true));
        applyScreen(screen.isChecked());
        screen.setOnCheckedChangeListener((b, on) -> {
            Prefs.get(this).edit().putBoolean(Prefs.KEEP_SCREEN, on).apply();
            applyScreen(on);
        });
        root.addView(screen);

        CheckBox auto = new CheckBox(this);
        auto.setText("Démarrer quand le casque USB est branché, arrêter quand il est débranché");
        auto.setChecked(p.getBoolean(Prefs.AUTO_USB, true));
        auto.setOnCheckedChangeListener((b, on) -> Prefs.get(this).edit().putBoolean(Prefs.AUTO_USB, on).apply());
        root.addView(auto);

        CheckBox low = new CheckBox(this);
        low.setText("Latence minimale (petites coupures possibles pendant les pics Wi-Fi)");
        low.setChecked(p.getBoolean(Prefs.LOW_LATENCY, false));
        low.setOnCheckedChangeListener((b, on) -> {
            Prefs.get(this).edit().putBoolean(Prefs.LOW_LATENCY, on).apply();
            restartIfRunning();
        });
        root.addView(low);

        Button battery = new Button(this);
        battery.setText("Ne pas limiter en arrière-plan (batterie)");
        battery.setOnClickListener(v -> askBatteryExemption());
        root.addView(battery);

        // Inside another app, that app brings the updates.
        if (!AudioRelay.embedded(this)) {
            addUpdateButton(root);
        }

        Button copy = new Button(this);
        copy.setText("Copier (stats + journal)");
        copy.setOnClickListener(v -> {
            String text = "AudioRelay Android\n" + devices.getText() + "\n\n" + (RelayService.running ? Native.status() : "Service arrêté.");
            android.content.ClipboardManager cm = (android.content.ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            cm.setPrimaryClip(android.content.ClipData.newPlainText("AudioRelay", text));
            Toast.makeText(this, "Copié", Toast.LENGTH_SHORT).show();
        });
        root.addView(copy);

        status = new TextView(this);
        status.setTypeface(Typeface.MONOSPACE);
        status.setTextSize(TypedValue.COMPLEX_UNIT_SP, 12);
        status.setTextIsSelectable(true);
        status.setPadding(0, pad, 0, 0);
        root.addView(status);

        ScrollView scroll = new ScrollView(this);
        scroll.addView(root);
        if (Build.VERSION.SDK_INT >= 30) {
            // Apps targeting Android 15 draw under the system bars.
            scroll.setOnApplyWindowInsetsListener((v, in) -> {
                Insets bars = in.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
                v.setPadding(bars.left, bars.top, bars.right, bars.bottom);
                return WindowInsets.CONSUMED;
            });
        }
        setContentView(scroll);

        List<String> perms = new ArrayList<>();
        if (checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            perms.add(android.Manifest.permission.RECORD_AUDIO);
        }
        if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission("android.permission.POST_NOTIFICATIONS") != PackageManager.PERMISSION_GRANTED) {
            perms.add("android.permission.POST_NOTIFICATIONS");
        }
        if (!perms.isEmpty()) {
            requestPermissions(perms.toArray(new String[0]), 1);
        } else if (p.getBoolean(Prefs.RUNNING, false) && !RelayService.running) {
            startRelay();
        }
        if (p.getString(Prefs.PASSWORD, "").isEmpty()) {
            askPassword();
        }
    }

    private void addUpdateButton(LinearLayout root) {
        Button update = new Button(this);
        update.setText("Mettre à jour (build " + Updater.installedBuild(this) + ")");
        update.setOnClickListener(v -> {
            if (!Updater.canInstall(this)) {
                Toast.makeText(this, "Autorisez « Installer des applis inconnues » pour AudioRelay, puis revenez", Toast.LENGTH_LONG).show();
                Updater.openInstallPermission(this);
                return;
            }
            update.setEnabled(false);
            Updater.run(this, (text, busy) -> {
                update.setText(text);
                update.setEnabled(!busy);
            });
        });
        root.addView(update);
        // Tell when a newer build exists.
        new Thread(() -> {
            int latest = Updater.latestBuild();
            if (latest > Updater.installedBuild(this)) {
                runOnUiThread(() -> update.setText("Mettre à jour : build " + latest + " disponible"));
            }
        }, "update-check").start();
    }

    @Override
    public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
        if (Prefs.get(this).getBoolean(Prefs.RUNNING, false) && !RelayService.running) {
            startRelay();
        } else if (RelayService.running) {
            // The microphone may have just been allowed.
            startService(new Intent(this, RelayService.class).setAction(RelayService.ACTION_DEVICES));
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        handler.post(refresh);
    }

    @Override
    protected void onPause() {
        handler.removeCallbacks(refresh);
        super.onPause();
    }

    private void startRelay() {
        if (Prefs.get(this).getString(Prefs.PASSWORD, "").isEmpty()) {
            Toast.makeText(this, "Choisissez d'abord un mot de passe", Toast.LENGTH_LONG).show();
            askPassword();
            return;
        }
        startForegroundService(new Intent(this, RelayService.class));
    }

    private void restartIfRunning() {
        if (RelayService.running) {
            startService(new Intent(this, RelayService.class).setAction(RelayService.ACTION_STOP));
            handler.postDelayed(this::startRelay, 700);
        }
    }

    private void askPassword() {
        final EditText e = new EditText(this);
        e.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD);
        e.setHint("mot de passe");
        new AlertDialog.Builder(this)
                .setTitle("Mot de passe AudioRelay")
                .setMessage("Les PC devront taper ce mot de passe une fois (menu « Mot de passe » de l'icône AudioRelay sur Windows).")
                .setView(e)
                .setPositiveButton("Enregistrer", (d, w) -> {
                    String v = e.getText().toString();
                    if (v.isEmpty()) {
                        Toast.makeText(this, "Mot de passe vide : refusé", Toast.LENGTH_LONG).show();
                        return;
                    }
                    Prefs.get(this).edit().putString(Prefs.PASSWORD, v).apply();
                    restartIfRunning();
                    update();
                })
                .setNegativeButton("Annuler", null)
                .show();
    }

    private void askBatteryExemption() {
        PowerManager pm = (PowerManager) getSystemService(POWER_SERVICE);
        if (pm.isIgnoringBatteryOptimizations(getPackageName())) {
            Toast.makeText(this, "Déjà autorisé", Toast.LENGTH_SHORT).show();
            return;
        }
        try {
            startActivity(new Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:" + getPackageName())));
        } catch (RuntimeException ex) {
            startActivity(new Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS));
        }
    }

    private void applyScreen(boolean on) {
        if (on) {
            getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        } else {
            getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        }
    }

    private void update() {
        boolean on = RelayService.running;
        toggle.setText(on ? "Arrêter" : "Démarrer");
        if (!on) {
            headline.setText("Arrêté");
        } else {
            int n = Native.clients();
            int lat = Native.latencyUs();
            if (n == 0) {
                headline.setText("En marche, en attente d'un PC");
            } else if (lat > 0) {
                headline.setText(String.format(Locale.FRANCE, "Latence : %.1f ms (%d PC)", lat / 1000.0, n));
            } else {
                headline.setText(n + " PC connecté(s), mesure en cours");
            }
        }
        boolean hasPw = !Prefs.get(this).getString(Prefs.PASSWORD, "").isEmpty();
        passwordState.setText("Mot de passe : " + (hasPw ? "configuré" : "aucun (les PC seront refusés)"));
        Devices.Choice c = Devices.choose(this);
        StringBuilder sb = new StringBuilder();
        sb.append("Sortie choisie : ").append(c.outName);
        if (c.outCount > 1) {
            sb.append(" [").append(c.outIndex + 1).append('/').append(c.outCount).append(']');
        }
        sb.append("\nMicro : ").append(c.inId > 0 ? c.inName : (checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED ? "aucun micro USB" : "autorisation refusée"));
        if (!RelayService.band.isEmpty()) {
            sb.append("\nRéseau : ").append(RelayService.band);
        }
        for (String d : RelayService.describeUsb(this)) {
            sb.append("\n  · USB ").append(d);
        }
        devices.setText(sb.toString());
        output.setEnabled(c.outCount > 1);
        status.setText(on ? Native.status() : "");
    }

    private int dp(int v) {
        return (int) TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, v, getResources().getDisplayMetrics());
    }
}
