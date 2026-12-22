package io.github.kierandevvs.odinsmirror;

import android.content.Context;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.media.projection.MediaProjection;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Display;
import android.view.Surface;
import java.nio.ByteBuffer;

/** The phone's screen as H.264, straight from Android's compositor into the hardware encoder. Works on its own thread. */
final class Screen {
    /** The longer side is never sent bigger than the first of these the encoder takes. */
    private static final int[] LONGEST = {2400, 1920, 1600, 1280, 960};
    /** Asked for a keyframe and nothing came: the screen is still, so make Android draw it again. */
    private static final int STILL_MS = 120;

    private final Handler work;
    private final HandlerThread thread;
    private final DisplayManager displays;
    private final MediaProjection projection;
    private final int dpi;

    private boolean wanted;
    private int kbps = 8000;
    private int fps = 60;
    /** H.265 rather than H.264. */
    private boolean hevc;
    private MediaCodec codec;
    private Surface surface;
    /** Android allows one of these for each time the user agrees to share, so it's kept. */
    private VirtualDisplay display;
    /** The screen's size when the encoder was opened. */
    private int screenW, screenH;
    private long lastOut;

    private final DisplayManager.DisplayListener turned = new DisplayManager.DisplayListener() {
        @Override public void onDisplayAdded(int id) {}
        @Override public void onDisplayRemoved(int id) {}
        @Override public void onDisplayChanged(int id) {
            if (id != Display.DEFAULT_DISPLAY || codec == null) return;
            DisplayMetrics m = size();
            if (m.widthPixels != screenW || m.heightPixels != screenH) reopen();
        }
    };

    Screen(Context c, MediaProjection p) {
        projection = p;
        displays = c.getSystemService(DisplayManager.class);
        thread = new HandlerThread("om-screen");
        thread.start();
        work = new Handler(thread.getLooper());
        dpi = size().densityDpi;
        displays.registerDisplayListener(turned, work);
    }

    @SuppressWarnings("deprecation") // The newer way needs a window, which a service hasn't got.
    private DisplayMetrics size() {
        DisplayMetrics m = new DisplayMetrics();
        displays.getDisplay(Display.DEFAULT_DISPLAY).getRealMetrics(m);
        return m;
    }

    void on(boolean on) {
        work.post(() -> {
            wanted = on;
            if (on && codec == null) open();
            if (!on) shut();
        });
    }

    void settings(int newKbps, int newFps, boolean newHevc) {
        work.post(() -> {
            boolean restart = newFps != fps || newHevc != hevc;
            kbps = newKbps;
            fps = newFps;
            hevc = newHevc;
            if (codec == null) return;
            if (restart) {
                reopen();
            } else {
                Bundle b = new Bundle();
                b.putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, kbps * 1000);
                codec.setParameters(b);
            }
        });
    }

    void keyframe() {
        work.post(() -> {
            if (codec == null) return;
            Bundle b = new Bundle();
            b.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
            codec.setParameters(b);
            long asked = System.nanoTime();
            MediaCodec from = codec;
            work.postDelayed(() -> {
                if (codec == from && codec != null && lastOut < asked) {
                    display.setSurface(null);
                    display.setSurface(surface);
                }
            }, STILL_MS);
        });
    }

    void close() {
        work.post(() -> {
            wanted = false;
            shut();
            displays.unregisterDisplayListener(turned);
            if (display != null) display.release();
            display = null;
            thread.quitSafely();
        });
    }

    private void reopen() {
        shut();
        if (wanted) open();
    }

    private void shut() {
        if (display != null) display.setSurface(null);
        MediaCodec c = codec;
        codec = null;
        if (c != null) {
            try {
                c.stop();
            } catch (IllegalStateException e) {
                Log.i(Phone.TAG, "stop the encoder: " + e);
            }
            c.release();
        }
        if (surface != null) surface.release();
        surface = null;
    }

    private void open() {
        DisplayMetrics m = size();
        screenW = m.widthPixels;
        screenH = m.heightPixels;
        Throwable last = null;
        // H.264, which every phone encodes, if H.265 won't do.
        for (String type : hevc ? new String[] {MediaFormat.MIMETYPE_VIDEO_HEVC, MediaFormat.MIMETYPE_VIDEO_AVC} : new String[] {MediaFormat.MIMETYPE_VIDEO_AVC}) {
            for (int longest : LONGEST) {
                try {
                    open(type, longest);
                    return;
                } catch (Exception e) {
                    Log.i(Phone.TAG, type + " encoder at " + longest + ": " + e);
                    last = e;
                    shut();
                }
            }
        }
        Phone.state(Phone.STATE_FAILED, "This phone's video encoder didn't start: " + last);
    }

    private void open(String type, int longest) throws Exception {
        MediaCodec c = MediaCodec.createEncoderByType(type);
        codec = c;
        MediaCodecInfo.VideoCapabilities can = c.getCodecInfo().getCapabilitiesForType(type).getVideoCapabilities();
        float scale = Math.min(1f, longest / (float) Math.max(screenW, screenH));
        int ax = Math.max(2, can.getWidthAlignment()), ay = Math.max(2, can.getHeightAlignment());
        int w = Math.round(screenW * scale / ax) * ax, h = Math.round(screenH * scale / ay) * ay;
        if (!can.isSizeSupported(w, h)) throw new IllegalArgumentException(w + "x" + h + " isn't supported");
        MediaFormat f = MediaFormat.createVideoFormat(type, w, h);
        f.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
        f.setInteger(MediaFormat.KEY_BIT_RATE, kbps * 1000);
        f.setInteger(MediaFormat.KEY_FRAME_RATE, fps);
        // Keyframes only when someone asks.
        f.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 3600);
        f.setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR);
        f.setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0);
        f.setInteger(MediaFormat.KEY_LATENCY, 1);
        f.setInteger(MediaFormat.KEY_PRIORITY, 0);
        f.setFloat("max-fps-to-encoder", fps);
        // The last picture a few times more once the screen is still: some
        // decoders hold on to one until more come.
        f.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000);
        f.setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709);
        f.setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED);
        f.setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO);
        c.setCallback(new Out(w, h, type.equals(MediaFormat.MIMETYPE_VIDEO_HEVC)), work);
        c.configure(f, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
        surface = c.createInputSurface();
        c.start();
        if (display == null) {
            display = projection.createVirtualDisplay("Odin's Mirror", w, h, dpi, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, surface, null, work);
        } else {
            display.resize(w, h, dpi);
            display.setSurface(surface);
        }
        Log.i(Phone.TAG, "sharing " + w + "x" + h + " at " + fps + " fps, " + kbps + " kbps with " + c.getName());
    }

    private final class Out extends MediaCodec.Callback {
        private final int w, h;
        private final boolean hevc;

        Out(int w, int h, boolean hevc) {
            this.w = w;
            this.h = h;
            this.hevc = hevc;
        }

        @Override
        public void onInputBufferAvailable(MediaCodec c, int i) {}

        @Override
        public void onOutputFormatChanged(MediaCodec c, MediaFormat f) {
            if (c != codec) return;
            ByteBuffer sps = f.getByteBuffer("csd-0"), pps = f.getByteBuffer("csd-1");
            int a = sps == null ? 0 : sps.remaining(), b = pps == null ? 0 : pps.remaining();
            byte[] head = new byte[a + b];
            if (a > 0) sps.duplicate().get(head, 0, a);
            if (b > 0) pps.duplicate().get(head, a, b);
            boolean bt709 = f.getInteger(MediaFormat.KEY_COLOR_STANDARD, 0) == MediaFormat.COLOR_STANDARD_BT709;
            boolean full = f.getInteger(MediaFormat.KEY_COLOR_RANGE, 0) == MediaFormat.COLOR_RANGE_FULL;
            Phone.format(w, h, hevc, bt709, full, head);
        }

        @Override
        public void onOutputBufferAvailable(MediaCodec c, int i, MediaCodec.BufferInfo info) {
            if (c != codec) return;
            // The headers come with the format.
            if ((info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) == 0 && info.size > 0) {
                lastOut = System.nanoTime();
                boolean key = (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0;
                Phone.frame(c.getOutputBuffer(i), info.offset, info.size, key, Math.max(0, lastOut / 1000 - info.presentationTimeUs));
            }
            c.releaseOutputBuffer(i, false);
        }

        @Override
        public void onError(MediaCodec c, MediaCodec.CodecException e) {
            Log.w(Phone.TAG, "encoder", e);
            if (c == codec) work.postDelayed(Screen.this::reopen, 500);
        }
    }
}
