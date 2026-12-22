package io.github.kierandevvs.odinsmirror;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.GestureDescription;
import android.graphics.Path;
import android.hardware.display.DisplayManager;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.SystemClock;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Display;
import java.util.ArrayDeque;

/**
 * One finger on the screen, moved live: a press that stays down goes to Android in short pieces, each begun when
 * the last is done. Works on its own thread.
 */
final class Fingers {
    static final int UP = 0;
    static final int DOWN = 1;
    static final int MOVE = 2;

    /** How long one piece of a movement takes, in ms: about a frame. */
    private static final int PIECE = 12;
    /** After the last scroll, the finger doing it is lifted. */
    private static final int SCROLL_ENDS = 150;
    /** A touch of ours is heard of (see Control.watch) within this. */
    private static final int HEARD = 1000;

    private static final class Step {
        final int kind;
        final float x, y;

        Step(int kind, float x, float y) {
            this.kind = kind;
            this.x = x;
            this.y = y;
        }
    }

    private final AccessibilityService service;
    private final HandlerThread thread = new HandlerThread("om-touch");
    private final Handler work;
    private final ArrayDeque<Step> steps = new ArrayDeque<>();
    /** What Android is busy with; null when no finger is down. */
    private GestureDescription.StrokeDescription stroke;
    private boolean busy;
    private float x, y;
    /** The finger a viewer's scrolling moves. */
    private boolean scrolling;
    private float scrollX, scrollY;
    /** Our own touches that haven't been heard of yet, and when the last one went. */
    private int unheard;
    private long lastDown;

    private final Runnable lift = () -> {
        if (scrolling) add(UP, scrollX, scrollY);
        scrolling = false;
    };

    Fingers(AccessibilityService s) {
        service = s;
        thread.start();
        work = new Handler(thread.getLooper());
    }

    void close() {
        thread.quitSafely();
    }

    /** Is the touch just heard of one of ours? */
    synchronized boolean ours() {
        if (unheard == 0 || SystemClock.uptimeMillis() - lastDown > HEARD) {
            unheard = 0;
            return false;
        }
        unheard--;
        return true;
    }

    /** The screen as it's turned now, in pixels. */
    @SuppressWarnings("deprecation") // The newer way leaves out the bars on some versions.
    private DisplayMetrics size() {
        DisplayMetrics m = new DisplayMetrics();
        service.getSystemService(DisplayManager.class).getDisplay(Display.DEFAULT_DISPLAY).getRealMetrics(m);
        return m;
    }

    /** Places are fractions of the screen. */
    void touch(int kind, float partX, float partY) {
        work.post(() -> {
            if (kind == MOVE && stroke == null && steps.isEmpty()) return; // A pointer, not a finger.
            DisplayMetrics m = size();
            float toX = partX * (m.widthPixels - 1), toY = partY * (m.heightPixels - 1);
            if (kind == DOWN) lift.run();
            add(kind, toX, toY);
        });
    }

    /** Move whatever is at (atX, atY) by this much, as a finger there would. */
    void scroll(float partX, float partY, float partDx, float partDy) {
        work.post(() -> {
            work.removeCallbacks(lift);
            DisplayMetrics m = size();
            float w = m.widthPixels, h = m.heightPixels;
            float atX = partX * w, atY = partY * h, dx = partDx * w, dy = partDy * h;
            float nx = scrollX + dx, ny = scrollY + dy;
            if (scrolling && (nx < 1 || ny < 1 || nx > w - 1 || ny > h - 1)) lift.run(); // Out of room: again from the start.
            if (!scrolling) {
                scrolling = true;
                scrollX = atX;
                scrollY = atY;
                add(DOWN, atX, atY);
                nx = atX + dx;
                ny = atY + dy;
            }
            scrollX = Math.max(1, Math.min(w - 1, nx));
            scrollY = Math.max(1, Math.min(h - 1, ny));
            add(MOVE, scrollX, scrollY);
            work.postDelayed(lift, SCROLL_ENDS);
        });
    }

    private void add(int kind, float toX, float toY) {
        steps.add(new Step(kind, Math.max(0, toX), Math.max(0, toY)));
        next();
    }

    private void next() {
        while (!busy) {
            Step s = steps.poll();
            if (s == null) return;
            // Moving or lifting a finger that isn't down (Android took it away).
            if ((s.kind == DOWN) != (stroke == null)) continue;
            Path p = new Path();
            if (s.kind == DOWN) {
                p.moveTo(s.x, s.y);
                stroke = new GestureDescription.StrokeDescription(p, 0, 1, true);
                synchronized (this) {
                    unheard++;
                    lastDown = SystemClock.uptimeMillis();
                }
            } else {
                p.moveTo(x, y);
                p.lineTo(s.x, s.y);
                // Everything up to the next press or lift in one go.
                while (s.kind == MOVE && steps.peek() != null && steps.peek().kind == MOVE) {
                    s = steps.poll();
                    p.lineTo(s.x, s.y);
                }
                stroke = stroke.continueStroke(p, 0, s.kind == MOVE ? PIECE : 1, s.kind == MOVE);
            }
            x = s.x;
            y = s.y;
            send(s.kind == UP);
        }
    }

    private void send(boolean last) {
        GestureDescription g = new GestureDescription.Builder().addStroke(stroke).build();
        if (last) stroke = null;
        busy = service.dispatchGesture(g, new AccessibilityService.GestureResultCallback() {
            @Override
            public void onCompleted(GestureDescription d) {
                busy = false;
                next();
            }

            @Override
            public void onCancelled(GestureDescription d) {
                // Someone touched the phone, and Android let go of ours.
                busy = false;
                stroke = null;
                scrolling = false;
                Control.touched();
                next();
            }
        }, work);
        if (!busy) {
            Log.w(Phone.TAG, "a touch was refused");
            stroke = null;
        }
    }
}
