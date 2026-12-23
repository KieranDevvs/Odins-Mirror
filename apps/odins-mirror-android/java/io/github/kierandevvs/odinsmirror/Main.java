package io.github.kierandevvs.odinsmirror;

import android.Manifest;
import android.app.NativeActivity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.media.projection.MediaProjectionConfig;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Process;
import android.view.InputDevice;
import java.util.ArrayList;

/** The app's window. Everything in it is drawn by the Rust side; this only asks Android's own questions. */
public class Main extends NativeActivity {
    private static final int ASK_PERMISSIONS = 1;
    private static final int ASK_SCREEN = 2;
    private static final int ASK_FILES = 3;
    private static final int ASK_NOTICES = 4;

    @Override
    protected void onCreate(Bundle state) {
        // Before the Rust side starts, which is in super.onCreate.
        Phone.open(this);
        super.onCreate(state);
        // Controllers' sticks as they move, not once per frame.
        if (Build.VERSION.SDK_INT >= 30) getWindow().getDecorView().requestUnbufferedDispatch(InputDevice.SOURCE_CLASS_JOYSTICK);
    }

    @Override
    public void onWindowFocusChanged(boolean focused) {
        super.onWindowFocusChanged(focused);
        if (!focused) Phone.controllers(false);
    }

    @Override
    protected void onDestroy() {
        Phone.closed(this);
        // The Rust side isn't told that its window is gone for good, and
        // super.onDestroy would wait for it to end: forever, with the app stuck
        // on its logo when it's opened again. It can't start twice in a process
        // either, so this one ends here, and Android starts another when needed.
        Process.killProcess(Process.myPid());
    }

    /** Ask for what sharing needs, ending with Android's own "share your screen?". */
    void askToShare() {
        ArrayList<String> want = new ArrayList<>();
        if (Build.VERSION.SDK_INT >= 29) want.add(Manifest.permission.RECORD_AUDIO);
        if (Build.VERSION.SDK_INT >= 33) want.add(Manifest.permission.POST_NOTIFICATIONS);
        want.removeIf(p -> checkSelfPermission(p) == PackageManager.PERMISSION_GRANTED);
        if (want.isEmpty()) {
            askForScreen();
        } else {
            requestPermissions(want.toArray(new String[0]), ASK_PERMISSIONS);
        }
    }

    @Override
    public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
        // Without sound or notifications it still works, so carry on either way.
        if (code == ASK_PERMISSIONS) askForScreen();
        if (code == ASK_NOTICES) askingToNotify = false;
    }

    /** Whether that question is on the screen. */
    volatile boolean askingToNotify;

    /** For saying that an update is done. */
    void askToNotify() {
        String p = Manifest.permission.POST_NOTIFICATIONS;
        if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission(p) != PackageManager.PERMISSION_GRANTED) {
            askingToNotify = true;
            runOnUiThread(() -> requestPermissions(new String[] {p}, ASK_NOTICES));
        }
    }

    void chooseFiles() {
        try {
            startActivityForResult(Files.choose(), ASK_FILES);
        } catch (android.content.ActivityNotFoundException e) {
            Phone.picked(3, "There's no app here to choose files with.");
        }
    }

    private void askForScreen() {
        MediaProjectionManager m = getSystemService(MediaProjectionManager.class);
        // The whole screen: sharing one app would leave the viewer stuck in it.
        Intent ask = Build.VERSION.SDK_INT >= 34
                ? m.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
                : m.createScreenCaptureIntent();
        startActivityForResult(ask, ASK_SCREEN);
    }

    @Override
    protected void onActivityResult(int code, int result, Intent data) {
        if (code == ASK_FILES) Files.chosen(result == RESULT_OK ? data : null);
        if (code != ASK_SCREEN) return;
        if (result != RESULT_OK || data == null) {
            Phone.state(Phone.STATE_OFF, "");
            return;
        }
        startForegroundService(new Intent(this, Sharing.class).putExtra("result", result).putExtra("data", data));
    }
}
