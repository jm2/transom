// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.jm2.transom;

import android.app.Activity;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.provider.OpenableColumns;
import android.util.Log;
import android.widget.Toast;

import java.io.IOException;
import java.io.InputStream;
import java.util.Arrays;

/**
 * Takes rdp:// links and .rdp files from other apps and hands them to Transom, which
 * asks before it connects. GTK's activity could take them, but it would open a window
 * for each, and GIO rewrites Microsoft's kind of link.
 */
public final class OpenActivity extends Activity {
    /** The most Transom reads of an .rdp file; one byte more tells it the file is larger. */
    private static final int MAX_SIZE = 1024 * 1024;
    /**
     * The most files read at once. Another app could send endless files that never
     * finish, each holding a thread and a buffer.
     */
    private static final int MAX_READING = 4;
    /** Files being read, in every OpenActivity (all on the main thread). */
    private static int readingAll;
    /** Files this one is still reading. */
    private int reading;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        take(getIntent());
    }

    /** Another link or file while this is still reading one. */
    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        take(intent);
    }

    private void take(Intent intent) {
        Uri uri = intent.getData();
        if (uri != null && "rdp".equalsIgnoreCase(uri.getScheme())) {
            Platform.open(Platform.LINK, intent.getDataString(), null);
        } else if (uri != null && "content".equals(uri.getScheme())) {
            if (readingAll >= MAX_READING) {
                Log.w(Platform.TAG, "too many files from other apps at once");
                Toast.makeText(this, R.string.unreadable, Toast.LENGTH_LONG).show();
            } else {
                read(uri);
            }
        }
        if (reading == 0) {
            finish();
        }
    }

    /** On a thread of its own: the other app may have to download it first. */
    private void read(Uri uri) {
        reading++;
        readingAll++;
        new Thread(() -> {
            try {
                String name = name(uri);
                byte[] content = content(uri);
                runOnUiThread(() -> Platform.open(Platform.FILE, name, content));
            } catch (Exception e) {
                Log.w(Platform.TAG, "reading a file from another app", e);
                runOnUiThread(() -> Toast.makeText(this, R.string.unreadable, Toast.LENGTH_LONG).show());
            }
            runOnUiThread(() -> {
                readingAll--;
                if (--reading == 0) {
                    finish();
                }
            });
        }).start();
    }

    private byte[] content(Uri uri) throws IOException {
        byte[] buffer = new byte[MAX_SIZE + 1];
        int size = 0;
        try (InputStream in = getContentResolver().openInputStream(uri)) {
            for (int n; size < buffer.length && (n = in.read(buffer, size, buffer.length - size)) > 0; ) {
                size += n;
            }
        }
        return Arrays.copyOf(buffer, size);
    }

    /** The file's name. Its app needn't tell, even when it lets Transom read the file. */
    private String name(Uri uri) {
        try (Cursor c = getContentResolver().query(uri, new String[] {OpenableColumns.DISPLAY_NAME},
                null, null, null)) {
            if (c != null && c.moveToFirst() && c.getString(0) != null) {
                return c.getString(0);
            }
        } catch (RuntimeException e) {
            Log.w(Platform.TAG, "no name for a file from another app", e);
        }
        return "connection.rdp";
    }
}
