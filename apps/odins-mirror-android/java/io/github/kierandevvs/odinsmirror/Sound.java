package io.github.kierandevvs.odinsmirror;

import android.annotation.SuppressLint;
import android.content.Context;
import android.content.pm.PackageManager;
import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioPlaybackCaptureConfiguration;
import android.media.AudioRecord;
import android.media.projection.MediaProjection;
import android.os.Build;
import android.util.Log;

/** What the phone's apps are playing (Android 10 and later; apps can refuse). */
final class Sound {
    private final Context context;
    private final MediaProjection projection;
    private String now = "";
    private volatile Thread running;

    Sound(Context c, MediaProjection p) {
        context = c;
        projection = p;
    }

    /** `apps`: packages separated by commas, the only ones to capture or the ones to leave out. */
    synchronized void set(boolean on, boolean only, String apps) {
        String want = on ? only + ":" + apps : "";
        if (want.equals(now)) return;
        now = want;
        Thread old = running;
        running = null;
        if (old != null) {
            try {
                old.join(500);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
        if (!on || only && apps.isEmpty() || Build.VERSION.SDK_INT < 29) return;
        Thread t = new Thread(() -> capture(only, apps), "om-sound");
        running = t;
        t.start();
    }

    @SuppressLint("MissingPermission") // Without it this throws, and there's no sound.
    private void capture(boolean only, String apps) {
        AudioRecord r = null;
        try {
            AudioPlaybackCaptureConfiguration.Builder b = new AudioPlaybackCaptureConfiguration.Builder(projection)
                    .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                    .addMatchingUsage(AudioAttributes.USAGE_GAME)
                    .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN);
            int listed = 0;
            for (String name : apps.split(",")) {
                try {
                    int uid = context.getPackageManager().getPackageUid(name, 0);
                    if (only) b.addMatchingUid(uid); else b.excludeUid(uid);
                    listed++;
                } catch (PackageManager.NameNotFoundException e) {
                    // Uninstalled since.
                }
            }
            if (only && listed == 0) return;
            // Never what this app itself is playing: a computer it's watching.
            if (!only) b.excludeUid(context.getApplicationInfo().uid);
            AudioFormat f = new AudioFormat.Builder()
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .setSampleRate(48000)
                    .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                    .build();
            int least = AudioRecord.getMinBufferSize(48000, AudioFormat.CHANNEL_IN_STEREO, AudioFormat.ENCODING_PCM_16BIT);
            r = new AudioRecord.Builder().setAudioFormat(f).setBufferSizeInBytes(Math.max(least, 960 * 2 * 4)).setAudioPlaybackCaptureConfig(b.build()).build();
            r.startRecording();
            Log.i(Phone.TAG, "sharing sound");
            short[] block = new short[960];
            while (running == Thread.currentThread()) {
                int n = r.read(block, 0, block.length);
                if (n < 0) throw new IllegalStateException("read: " + n);
                if (n == block.length) Phone.sound(block);
            }
        } catch (Throwable t) {
            Log.w(Phone.TAG, "share the sound", t);
        } finally {
            if (r != null) r.release();
        }
    }
}
