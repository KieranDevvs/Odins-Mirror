package io.github.kierandevvs.odinsmirror;

import android.app.Activity;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ResolveInfo;
import android.net.Uri;
import android.os.Bundle;
import android.provider.Settings;
import android.util.Log;
import android.view.HapticFeedbackConstants;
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
    private static final int CLIPBOARD_IMAGE = 16;
    private static final int COPIED = 17;
    private static final int PICK = 18;
    private static final int CACHE = 19;
    private static final int CAN_SAVE = 20;
    private static final int CREATE = 21;
    private static final int FINISH = 22;
    private static final int DOWNLOADS = 23;
    private static final int FILES = 24;
    private static final int BROWSE = 25;
    private static final int MAY_INSTALL = 26;
    private static final int INSTALL = 27;
    private static final int NOTIFY = 28;
    private static final int CONTROLLERS = 29;
    private static final int SHAKE = 30;
    private static final int BUZZ = 31;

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

    /** Files to send: 0 none were chosen, 1 being read, 2 their paths, 3 why it failed. */
    static native void picked(int stage, String what);

    /** How installing an update went: PackageInstaller's STATUS_ and its words. */
    static native void installed(int status, String why);

    /** A controller came or went, or (`here` false) the window can't hear them for now. */
    static native void controllers(boolean here);

    /** A video stream begins: its size, colours and the bytes every keyframe needs before it. */
    static native void format(int width, int height, boolean hevc, boolean bt709, boolean full, byte[] head);

    /** An encoded picture, captured `age` microseconds ago. */
    static native void frame(ByteBuffer data, int offset, int size, boolean key, long age);

    /** 10 ms of sound: 48 kHz, stereo. */
    static native void sound(short[] samples);

    static void open(Main m) {
        app = m.getApplicationContext();
        main = m;
        Files.begin();
        init(Phone.class);
        control(Control.now != null);
        Controllers.listen(app);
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

    private static String run(int what, float a, float b, float c, float d, String s) throws Exception {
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
                if (sharing != null) sharing.screen.settings((int) a, (int) b, c != 0);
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
                Files.copy(s, a != 0);
                break;
            case CLIPBOARD_IMAGE:
                Files.copyImage(s);
                break;
            case COPIED:
                return Files.copied(a != 0);
            case PICK: {
                Main m = main;
                if (m != null) m.runOnUiThread(m::chooseFiles);
                break;
            }
            case CACHE:
                return Files.cache().toString();
            case CAN_SAVE:
                return Files.canSave() ? "yes" : "";
            case CREATE:
                return Files.create(s);
            case FINISH:
                return Files.finish(s, a != 0);
            case DOWNLOADS:
                Files.showDownloads();
                break;
            case BROWSE:
                if (s.startsWith("https://")) app.startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(s)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                break;
            case MAY_INSTALL:
                return Updated.may(a != 0) ? "yes" : "";
            case INSTALL:
                return Updated.install(new java.io.File(s));
            case NOTIFY: {
                Main m = main;
                if (m == null) return "";
                if (a != 0) m.askToNotify();
                return m.askingToNotify ? "yes" : "";
            }
            case CONTROLLERS:
                return Controllers.list();
            case SHAKE:
                Controllers.shake((int) a, (int) b, (int) c);
                break;
            case BUZZ: {
                // As Android does when a finger is held, unless its user turned that off.
                Main m = main;
                if (m != null) m.runOnUiThread(() -> m.getWindow().getDecorView().performHapticFeedback(HapticFeedbackConstants.LONG_PRESS));
                break;
            }
            case FILES:
                Notices.files(app, s);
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
        if (which == 0) {
            // Many phones scroll to it and light it up.
            String us = new ComponentName(m, Control.class).flattenToString();
            Bundle args = new Bundle();
            args.putString(":settings:fragment_args_key", us);
            i.putExtra(":settings:fragment_args_key", us).putExtra(":settings:show_fragment_args", args);
        }
        m.runOnUiThread(() -> m.startActivity(i));
    }

    private Phone() {}
}
