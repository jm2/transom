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
    /** Files still being read. */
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
            // The other app may have to download it first.
            reading++;
            new Thread(() -> {
                try {
                    String name = name(uri);
                    byte[] content = read(uri);
                    runOnUiThread(() -> Platform.open(Platform.FILE, name, content));
                } catch (Exception e) {
                    Log.w(Platform.TAG, "reading a file from another app", e);
                    runOnUiThread(() -> Toast.makeText(this, R.string.unreadable, Toast.LENGTH_LONG).show());
                }
                runOnUiThread(() -> {
                    if (--reading == 0) {
                        finish();
                    }
                });
            }).start();
        }
        if (reading == 0) {
            finish();
        }
    }

    private byte[] read(Uri uri) throws IOException {
        byte[] buffer = new byte[MAX_SIZE + 1];
        int size = 0;
        try (InputStream in = getContentResolver().openInputStream(uri)) {
            for (int n; size < buffer.length && (n = in.read(buffer, size, buffer.length - size)) > 0; ) {
                size += n;
            }
        }
        return Arrays.copyOf(buffer, size);
    }

    private String name(Uri uri) {
        try (Cursor c = getContentResolver().query(uri, new String[] {OpenableColumns.DISPLAY_NAME},
                null, null, null)) {
            if (c != null && c.moveToFirst() && c.getString(0) != null) {
                return c.getString(0);
            }
        }
        return "connection.rdp";
    }
}
