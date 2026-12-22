package io.github.kierandevvs.odinsmirror;

import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageInstaller;
import android.net.Uri;
import android.os.Build;
import android.provider.Settings;
import java.io.File;
import java.io.FileInputStream;
import java.io.InputStream;
import java.io.OutputStream;

/**
 * Putting a newer version of the app in place of this one, and hearing how that went. Android itself makes sure it's
 * signed with the same key. It ends the app to do it.
 */
public final class Updated extends BroadcastReceiver {
    private static final String HOW = "io.github.kierandevvs.odinsmirror.INSTALL";

    /** Whether Android lets this app install one; if not, `ask` opens the setting for it. */
    static boolean may(boolean ask) {
        Context c = Phone.app;
        if (c.getPackageManager().canRequestPackageInstalls()) return true;
        if (ask) {
            c.startActivity(new Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.fromParts("package", c.getPackageName(), null))
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        }
        return false;
    }

    /** Hand the file to Android. How it went is told to `onReceive`; "" if it didn't get that far. */
    static String install(File apk) throws Exception {
        Context c = Phone.app;
        PackageInstaller installer = c.getPackageManager().getPackageInstaller();
        for (PackageInstaller.SessionInfo old : installer.getMySessions()) installer.abandonSession(old.getSessionId());
        PackageInstaller.SessionParams p = new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        p.setAppPackageName(c.getPackageName());
        p.setSize(apk.length());
        // Android asks anyway the first time, and whenever else it sees fit.
        if (Build.VERSION.SDK_INT >= 31) p.setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED);
        int id = installer.createSession(p);
        try (PackageInstaller.Session s = installer.openSession(id)) {
            try (InputStream in = new FileInputStream(apk); OutputStream out = s.openWrite("app", 0, apk.length())) {
                byte[] buf = new byte[1 << 16];
                for (int n; (n = in.read(buf)) > 0; ) out.write(buf, 0, n);
                s.fsync(out);
            }
            // Android adds the outcome to it, so it has to be changeable.
            int flags = PendingIntent.FLAG_UPDATE_CURRENT | (Build.VERSION.SDK_INT >= 31 ? PendingIntent.FLAG_MUTABLE : 0);
            Intent how = new Intent(c, Updated.class).setAction(HOW);
            s.commit(PendingIntent.getBroadcast(c, id, how, flags).getIntentSender());
        } catch (Exception e) {
            installer.abandonSession(id);
            throw e;
        }
        return "ok";
    }

    @Override
    public void onReceive(Context c, Intent i) {
        if (Intent.ACTION_MY_PACKAGE_REPLACED.equals(i.getAction())) {
            Notices.updated(c);
            return;
        }
        // Nobody's waiting if the app has been closed since.
        if (!HOW.equals(i.getAction()) || Phone.main == null) return;
        int status = i.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE);
        if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
            Intent ask = i.getParcelableExtra(Intent.EXTRA_INTENT);
            if (ask != null) Phone.main.startActivity(ask);
            return;
        }
        String why = i.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE);
        Phone.installed(status, why == null ? "" : why);
    }
}
