package io.github.kierandevvs.odinsmirror;

import android.content.Context;
import android.hardware.input.InputManager;
import android.os.Build;
import android.os.CombinedVibration;
import android.os.Handler;
import android.os.Looper;
import android.os.VibrationEffect;
import android.os.Vibrator;
import android.os.VibratorManager;
import android.view.InputDevice;
import android.view.KeyEvent;

/** Game controllers connected to this phone. What they do goes straight to the Rust side (src/pads.rs). */
final class Controllers {
    /** Games say when to stop; this is for when nobody does. */
    private static final long LONGEST_SHAKE_MS = 10_000;

    private static boolean listening;

    /** Say when they come and go, from now on. */
    static void listen(Context c) {
        if (listening) return;
        listening = true;
        InputManager m = c.getSystemService(InputManager.class);
        m.registerInputDeviceListener(new InputManager.InputDeviceListener() {
            @Override
            public void onInputDeviceAdded(int id) {
                Phone.controllers(true);
            }

            @Override
            public void onInputDeviceRemoved(int id) {
                Phone.controllers(true);
            }

            @Override
            public void onInputDeviceChanged(int id) {
                Phone.controllers(true);
            }
        }, new Handler(Looper.getMainLooper()));
    }

    /** Each one's number, a tab, and "1" if its triggers are analogue, a line each. */
    static String list() {
        StringBuilder out = new StringBuilder();
        for (int id : InputDevice.getDeviceIds()) {
            InputDevice d = InputDevice.getDevice(id);
            if (d == null || d.isVirtual() || !d.supportsSource(InputDevice.SOURCE_GAMEPAD)) continue;
            // Some phones' fingerprint readers and the like claim to be one.
            boolean[] has = d.hasKeys(KeyEvent.KEYCODE_BUTTON_A, KeyEvent.KEYCODE_BUTTON_B);
            if (!has[0] || !has[1]) continue;
            boolean analog = axis(d, android.view.MotionEvent.AXIS_LTRIGGER) || axis(d, android.view.MotionEvent.AXIS_BRAKE);
            out.append(id).append('\t').append(analog ? '1' : '0').append('\n');
        }
        return out.toString();
    }

    private static boolean axis(InputDevice d, int axis) {
        return d.getMotionRange(axis, InputDevice.SOURCE_JOYSTICK) != null;
    }

    /** Shake until told otherwise: the strong motor and the weak one, 0 to 255. */
    static void shake(int id, int strong, int weak) {
        InputDevice d = InputDevice.getDevice(id);
        if (d == null) return;
        if (Build.VERSION.SDK_INT >= 31) {
            VibratorManager m = d.getVibratorManager();
            int[] motors = m.getVibratorIds();
            if (motors.length >= 2) {
                if (strong == 0 && weak == 0) {
                    m.cancel();
                    return;
                }
                CombinedVibration.ParallelCombination both = CombinedVibration.startParallel();
                if (strong > 0) both.addVibrator(motors[0], effect(strong));
                if (weak > 0) both.addVibrator(motors[1], effect(weak));
                m.vibrate(both.combine());
                return;
            }
        }
        Vibrator v = d.getVibrator();
        int most = Math.max(strong, weak);
        if (!v.hasVibrator()) return;
        if (most == 0) {
            v.cancel();
        } else {
            v.vibrate(effect(most));
        }
    }

    private static VibrationEffect effect(int strength) {
        return VibrationEffect.createOneShot(LONGEST_SHAKE_MS, strength);
    }

    private Controllers() {}
}
