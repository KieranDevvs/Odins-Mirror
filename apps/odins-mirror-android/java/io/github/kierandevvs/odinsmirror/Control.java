package io.github.kierandevvs.odinsmirror;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.InputMethod;
import android.graphics.PixelFormat;
import android.os.Build;
import android.os.Bundle;
import android.os.SystemClock;
import android.util.Log;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowManager;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.inputmethod.EditorInfo;

/** Touches and types for viewers. Runs once its user has turned it on in Android's accessibility settings. */
public class Control extends AccessibilityService {
    static volatile Control now;

    final Fingers fingers = new Fingers(this);
    private View watcher;

    @Override
    protected void onServiceConnected() {
        watch();
        now = this;
        tell(true);
    }

    @Override
    public void onDestroy() {
        if (now == this) now = null;
        fingers.close();
        if (watcher != null) getSystemService(WindowManager.class).removeView(watcher);
        tell(false);
        super.onDestroy();
    }

    /** The Rust side is only there while the app is open. */
    private static void tell(boolean on) {
        if (Phone.app != null) Phone.control(on);
    }

    @Override
    public void onAccessibilityEvent(AccessibilityEvent e) {}

    @Override
    public void onInterrupt() {}

    /** A window of one see-through pixel that hears of touches elsewhere: the phone's own user comes first. */
    private void watch() {
        View v = new View(this);
        v.setOnTouchListener((view, e) -> {
            if (e.getAction() == MotionEvent.ACTION_OUTSIDE && !fingers.ours()) touched();
            return false;
        });
        WindowManager.LayoutParams p = new WindowManager.LayoutParams(1, 1, WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY,
                WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE | WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL | WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH,
                PixelFormat.TRANSLUCENT);
        p.gravity = Gravity.TOP | Gravity.START;
        try {
            getSystemService(WindowManager.class).addView(v, p);
            watcher = v;
        } catch (RuntimeException e) {
            Log.w(Phone.TAG, "watch for touches", e);
        }
    }

    static void touched() {
        if (Phone.app != null) Phone.touched();
    }

    private InputMethod.AccessibilityInputConnection field() {
        if (Build.VERSION.SDK_INT < 33) return null;
        InputMethod m = getInputMethod();
        return m == null || !m.getCurrentInputStarted() ? null : m.getCurrentInputConnection();
    }

    void text(String s) {
        InputMethod.AccessibilityInputConnection to = field();
        if (to != null) {
            to.commitText(s, 1, null);
        } else {
            edit(s, 0);
        }
    }

    void key(int code, int meta, boolean down) {
        InputMethod.AccessibilityInputConnection to = field();
        if (to != null) {
            if (code == KeyEvent.KEYCODE_ENTER && meta == 0) {
                if (down) enter(to, getInputMethod().getCurrentInputEditorInfo());
                return;
            }
            long t = SystemClock.uptimeMillis();
            to.sendKeyEvent(new KeyEvent(t, t, down ? KeyEvent.ACTION_DOWN : KeyEvent.ACTION_UP, code, 0, meta));
            return;
        }
        if (!down) return;
        // No text field (or an older Android, which can only change its text).
        switch (code) {
            case KeyEvent.KEYCODE_ENTER:
                AccessibilityNodeInfo n = findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
                if (n != null && n.isEditable() && Build.VERSION.SDK_INT >= 30) {
                    n.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.getId());
                } else {
                    pad(GLOBAL_ACTION_DPAD_CENTER);
                }
                break;
            case KeyEvent.KEYCODE_DEL:
                edit("", 1);
                break;
            case KeyEvent.KEYCODE_DPAD_UP:
                pad(GLOBAL_ACTION_DPAD_UP);
                break;
            case KeyEvent.KEYCODE_DPAD_DOWN:
                pad(GLOBAL_ACTION_DPAD_DOWN);
                break;
            case KeyEvent.KEYCODE_DPAD_LEFT:
                pad(GLOBAL_ACTION_DPAD_LEFT);
                break;
            case KeyEvent.KEYCODE_DPAD_RIGHT:
                pad(GLOBAL_ACTION_DPAD_RIGHT);
                break;
            default:
        }
    }

    private void pad(int action) {
        if (Build.VERSION.SDK_INT >= 33) performGlobalAction(action);
    }

    /** As a phone's keyboard does it: the field's own action (search, send...), or a new line. */
    private static void enter(InputMethod.AccessibilityInputConnection to, EditorInfo about) {
        int action = about == null ? 0 : about.imeOptions & EditorInfo.IME_MASK_ACTION;
        boolean line = about == null || (about.imeOptions & EditorInfo.IME_FLAG_NO_ENTER_ACTION) != 0;
        if (!line && action != EditorInfo.IME_ACTION_NONE && action != EditorInfo.IME_ACTION_UNSPECIFIED) {
            to.performEditorAction(action);
        } else {
            to.commitText("\n", 1, null);
        }
    }

    /** Before Android 13: rewrite the field's text with `add` in place of its selection, less `remove` characters before it. */
    private void edit(String add, int remove) {
        AccessibilityNodeInfo n = findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
        if (n == null || !n.isEditable()) return;
        CharSequence has = n.isShowingHintText() || n.getText() == null ? "" : n.getText();
        // Only its dots can be read, so it can be filled in but not added to.
        if (n.isPassword() && has.length() > 0 && remove == 0) return;
        int from = n.getTextSelectionStart(), to = n.getTextSelectionEnd();
        if (from < 0 || to < 0 || from > has.length() || to > has.length()) from = to = has.length();
        int start = Math.min(from, to), end = Math.max(from, to);
        if (start == end) start = Math.max(0, start - remove);
        Bundle b = new Bundle();
        b.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, has.subSequence(0, start) + add + has.subSequence(end, has.length()));
        n.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, b);
        Bundle at = new Bundle();
        at.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, start + add.length());
        at.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, start + add.length());
        n.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, at);
    }
}
