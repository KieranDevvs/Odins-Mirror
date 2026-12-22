package io.github.kierandevvs.odinsmirror;

import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.util.Log;

/** Runs while the phone is shared, which Android requires for capturing its screen. */
public class Sharing extends Service {
    static volatile Sharing now;

    Screen screen;
    private Sound sound;
    private MediaProjection projection;
    private PowerManager.WakeLock awake;
    private WifiManager.WifiLock wifi;

    @Override
    public IBinder onBind(Intent i) {
        return null;
    }

    @Override
    @SuppressWarnings("deprecation") // The one kind of lock that keeps the screen itself on.
    public int onStartCommand(Intent i, int flags, int id) {
        if (i == null || "stop".equals(i.getAction()) || projection != null) {
            if (projection == null || i != null && "stop".equals(i.getAction())) end("");
            return START_NOT_STICKY;
        }
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                startForeground(Notices.SHARING, Notices.sharing(this, 0), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
            } else {
                startForeground(Notices.SHARING, Notices.sharing(this, 0));
            }
            Intent data = i.getParcelableExtra("data");
            projection = getSystemService(MediaProjectionManager.class).getMediaProjection(i.getIntExtra("result", 0), data);
            projection.registerCallback(new MediaProjection.Callback() {
                @Override
                public void onStop() {
                    // From Android's own controls, or because the phone was locked.
                    end("");
                }
            }, new Handler(Looper.getMainLooper()));
            awake = getSystemService(PowerManager.class).newWakeLock(PowerManager.SCREEN_BRIGHT_WAKE_LOCK, "odins-mirror:watched");
            int mode = Build.VERSION.SDK_INT >= 29 ? WifiManager.WIFI_MODE_FULL_LOW_LATENCY : WifiManager.WIFI_MODE_FULL_HIGH_PERF;
            wifi = ((WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE)).createWifiLock(mode, "odins-mirror:watched");
            screen = new Screen(this, projection);
            sound = new Sound(this, projection);
            now = this;
            Phone.state(Phone.STATE_ON, "");
        } catch (Throwable t) {
            Log.w(Phone.TAG, "share the screen", t);
            end("Android wouldn't share the screen: " + t.getMessage());
        }
        return START_NOT_STICKY;
    }

    static void stop() {
        Sharing s = now;
        if (s != null) new Handler(Looper.getMainLooper()).post(() -> s.end(""));
    }

    /** On the main thread. `why`: what went wrong, if something did. */
    private void end(String why) {
        now = null;
        if (screen != null) screen.close();
        if (sound != null) sound.set(false, false, "");
        MediaProjection p = projection;
        projection = null;
        if (p != null) p.stop();
        hold(false);
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelf();
        Phone.state(why.isEmpty() ? Phone.STATE_OFF : Phone.STATE_FAILED, why);
    }

    /** Someone is watching: don't let the screen go off by itself, which would end it. */
    private void hold(boolean on) {
        if (awake != null && on != awake.isHeld()) {
            if (on) awake.acquire(); else awake.release();
        }
        if (wifi != null && on != wifi.isHeld()) {
            if (on) wifi.acquire(); else wifi.release();
        }
    }

    void watchers(int n) {
        screen.on(n > 0);
        new Handler(Looper.getMainLooper()).post(() -> {
            if (now != this) return;
            hold(n > 0);
            Notices.update(this, n);
        });
    }

    void sound(boolean on, boolean only, String apps) {
        sound.set(on, only, apps);
    }

    @Override
    public void onTaskRemoved(Intent i) {
        end("");
    }
}
