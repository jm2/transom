// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.jm2.transom;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.os.IBinder;
import android.util.Log;

/**
 * Runs in the foreground while a session is connected. Without it, Android cuts the
 * network soon after the window is hidden, and kills the process when the window is
 * closed, before Transom can disconnect.
 */
public final class SessionService extends Service {
    private static final String CHANNEL = "sessions", DISCONNECT = "disconnect";
    private static SessionService running;
    private static int sessions;

    /** On the main thread. */
    static void update(Context context, int count) {
        sessions = count;
        if (running != null) {
            running.show();
        } else if (count > 0) {
            // Each start is followed by onStartCommand, which calls show().
            try {
                context.startForegroundService(new Intent(context, SessionService.class));
            } catch (IllegalStateException e) { // not allowed from the background
                Log.w(Platform.TAG, "sessions won't outlive the window", e);
            }
        }
    }

    /** Shows the notification again: Android hides one posted before notifications were allowed. */
    static void refresh() {
        if (running != null) {
            running.show();
        }
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        running = this;
        if (DISCONNECT.equals(intent.getAction())) {
            Platform.event(Platform.DISCONNECT, null, null);
        }
        show();
        return START_NOT_STICKY;
    }

    private void show() {
        getSystemService(NotificationManager.class).createNotificationChannel(new NotificationChannel(
                CHANNEL, getString(R.string.sessions), NotificationManager.IMPORTANCE_LOW));
        Intent open = getPackageManager().getLaunchIntentForPackage(getPackageName());
        Intent disconnect = new Intent(this, SessionService.class).setAction(DISCONNECT);
        // No computer's name: the notification can show on a locked screen.
        startForeground(1, new Notification.Builder(this, CHANNEL)
                .setSmallIcon(R.drawable.ic_session)
                .setContentTitle(getString(sessions > 1 ? R.string.connected_many : R.string.connected, sessions))
                .setContentIntent(PendingIntent.getActivity(this, 0, open, PendingIntent.FLAG_IMMUTABLE))
                .addAction(new Notification.Action.Builder(null, getString(R.string.disconnect),
                        PendingIntent.getService(this, 0, disconnect, PendingIntent.FLAG_IMMUTABLE)).build())
                .setOngoing(true)
                .build());
        // Even when nothing is connected any more: Android requires startForeground()
        // after every startForegroundService().
        if (sessions == 0) {
            running = null; // a new session starts it again
            stopForeground(STOP_FOREGROUND_REMOVE);
            stopSelf();
        }
    }

    @Override
    public void onDestroy() {
        if (running == this) {
            running = null;
        }
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
