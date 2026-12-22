package io.github.kierandevvs.odinsmirror;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;

/** The app's notifications: that the phone is shared, and that someone is asking to be let in or has sent files. */
final class Notices {
    static final int SHARING = 1;
    private static final int ASKING = 2;
    private static final int FILES = 3;
    private static final int UPDATED = 4;

    private static NotificationManager manager(Context c) {
        NotificationManager m = c.getSystemService(NotificationManager.class);
        m.createNotificationChannel(new NotificationChannel("sharing", "While this phone is shared", NotificationManager.IMPORTANCE_LOW));
        m.createNotificationChannel(new NotificationChannel("asking", "Someone wants to connect or sent files, and updates", NotificationManager.IMPORTANCE_HIGH));
        return m;
    }

    private static PendingIntent open(Context c) {
        Intent i = new Intent(c, Main.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_SINGLE_TOP);
        return PendingIntent.getActivity(c, 0, i, PendingIntent.FLAG_IMMUTABLE);
    }

    static Notification sharing(Context c, int watchers) {
        manager(c);
        PendingIntent stop = PendingIntent.getService(c, 0, new Intent(c, Sharing.class).setAction("stop"), PendingIntent.FLAG_IMMUTABLE);
        String who = watchers == 0 ? "Nobody is watching." : watchers == 1 ? "1 person is watching." : watchers + " people are watching.";
        return new Notification.Builder(c, "sharing")
                .setSmallIcon(android.R.drawable.ic_menu_view)
                .setContentTitle("This phone is shared")
                .setContentText(who)
                .setContentIntent(open(c))
                .setOngoing(true)
                .addAction(new Notification.Action.Builder(null, "Stop sharing", stop).build())
                .build();
    }

    static void update(Context c, int watchers) {
        manager(c).notify(SHARING, sharing(c, watchers));
    }

    /** `who` wants to connect; answering is done in the app. Empty: nobody does any more. */
    static void asking(Context c, String who) {
        NotificationManager m = manager(c);
        if (who.isEmpty()) {
            m.cancel(ASKING);
            return;
        }
        tell(c, m, ASKING, who, "Tap to answer.");
    }

    /** Files to save, which is done in the app. Empty: not any more. */
    static void files(Context c, String what) {
        NotificationManager m = manager(c);
        if (what.isEmpty()) m.cancel(FILES);
        else tell(c, m, FILES, what, "Tap to save them.");
    }

    /** Installing an update ends the app, and Android doesn't let it open again by itself. */
    static void updated(Context c) {
        tell(c, manager(c), UPDATED, "Odin's Mirror is up to date", "Tap to open it again.");
    }

    private static void tell(Context c, NotificationManager m, int id, String what, String how) {
        m.notify(id, new Notification.Builder(c, "asking")
                .setSmallIcon(android.R.drawable.ic_menu_view)
                .setContentTitle(what)
                .setContentText(how)
                .setContentIntent(open(c))
                .setAutoCancel(true)
                .build());
    }

    private Notices() {}
}
