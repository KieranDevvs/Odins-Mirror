package io.github.kierandevvs.odinsmirror;

import android.app.Activity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ResolveInfo;
import android.net.Uri;
import android.provider.Settings;
import android.util.Log;
import java.nio.ByteBuffer;

/** Where the Rust side (src/phone.rs, with the same numbers) and Android meet. */
final class Phone {
    static final String TAG = "OdinsMirror";

    static final int STATE_OFF = 0;
    static final int STATE_ON = 1;
    static final int STATE_FAILED = 2;

    private static final int START = 1;
    private static final int STOP = 2;
    private static final int WATCHERS = 3;
    private static final int VIDEO = 4;
    private static final int KEYFRAME = 5;
    private static final int SOUND = 6;
    private static final int TOUCH = 7;
    private static final int SCROLL = 8;
    private static final int KEY = 9;
    private static final int TEXT = 10;
    private static final int ACTION = 11;
    private static final int ASKING = 12;
    private static final int CLIPBOARD = 13;
    private static final int APPS = 14;
    private static final int SETTINGS = 15;

    /** The running app, for calls that need one. */
    static Context app;
    static volatile Main main;

    static {
        System.loadLibrary("odins_mirror_android");
    }

    /** Gives the Rust side this class: it can't look it up from its own threads. */
    static native void init(Class<?> me);

    /** Sharing began, ended or failed (`why`). */
    static native void state(int state, String why);

    /** Whether viewers can touch and type here. */
    static native void control(boolean on);

    /** Someone is using the phone itself. */
    static native void touched();

    /** A video stream begins: its size, colours and the bytes every keyframe needs before it. */
    static native void format(int width, int height, boolean bt709, boolean full, byte[] head);

    /** An encoded picture, captured `age` microseconds ago. */
    static native void frame(ByteBuffer data, int offset, int size, boolean key, long age);

    /** 10 ms of sound: 48 kHz, stereo. */
    static native void sound(short[] samples);

    static void open(Main m) {
        app = m.getApplicationContext();
        main = m;
        init(Phone.class);
        control(Control.now != null);
    }

    static void closed(Main m) {
        if (main == m) main = null;
        // The Rust side ends with its window, and sharing with it.
        Sharing.stop();
    }

    /** Called from the Rust side, on any of its threads. */
    static String call(int what, float a, float b, float c, float d, String s) {
        try {
            return run(what, a, b, c, d, s);
        } catch (Throwable t) {
            Log.w(TAG, "call " + what, t);
            return "";
        }
    }

    private static String run(int what, float a, float b, float c, float d, String s) {
        Sharing sharing = Sharing.now;
        Control control = Control.now;
        switch (what) {
            case START: {
                Main m = main;
                if (m != null) m.runOnUiThread(m::askToShare);
                break;
            }
            case STOP:
                Sharing.stop();
                break;
            case WATCHERS:
                if (sharing != null) sharing.watchers((int) a);
                break;
            case VIDEO:
                if (sharing != null) sharing.screen.settings((int) a, (int) b);
                break;
            case KEYFRAME:
                if (sharing != null) sharing.screen.keyframe();
                break;
            case SOUND:
                if (sharing != null) sharing.sound(a != 0, b != 0, s);
                break;
            case TOUCH:
                if (control != null) control.fingers.touch((int) a, b, c);
                break;
            case SCROLL:
                if (control != null) control.fingers.scroll(a, b, c, d);
                break;
            case KEY:
                if (control != null) control.key((int) a, (int) b, c != 0);
                break;
            case TEXT:
                if (control != null) control.text(s);
                break;
            case ACTION:
                return control != null && control.performGlobalAction((int) a) ? "ok" : "";
            case ASKING:
                Notices.asking(app, s);
                break;
            case CLIPBOARD:
                app.getSystemService(ClipboardManager.class).setPrimaryClip(ClipData.newPlainText("Odin's Mirror", s));
                break;
            case APPS:
                return apps();
            case SETTINGS:
                settings((int) a);
                break;
            default:
                Log.w(TAG, "unknown call " + what);
        }
        return "";
    }

    /** Every app with an icon: its package, a tab and its name, a line each. */
    private static String apps() {
        StringBuilder out = new StringBuilder();
        Intent launcher = new Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER);
        for (ResolveInfo r : app.getPackageManager().queryIntentActivities(launcher, 0)) {
            String name = r.activityInfo.packageName;
            if (!name.equals(app.getPackageName())) {
                out.append(name).append('\t').append(r.loadLabel(app.getPackageManager()).toString().replace('\n', ' ')).append('\n');
            }
        }
        return out.toString();
    }

    private static void settings(int which) {
        Activity m = main;
        if (m == null) return;
        Intent i = which == 0
                ? new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)
                : new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", m.getPackageName(), null));
        m.runOnUiThread(() -> m.startActivity(i));
    }

    private Phone() {}
}
