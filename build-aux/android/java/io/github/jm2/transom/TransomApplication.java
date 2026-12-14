// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.jm2.transom;

import android.system.ErrnoException;
import android.system.Os;
import android.util.Base64;
import android.util.Log;

import org.gtk.android.RuntimeApplication;

import java.io.File;
import java.io.IOException;
import java.io.PrintWriter;
import java.security.KeyStore;
import java.util.Collections;

/** Prepares the process before GTK's runtime starts Transom's main(). */
public final class TransomApplication extends RuntimeApplication {
    @Override
    public void onCreate() {
        // GTK's runtime tells GLib about the configuration and data directories only.
        setenv("HOME", getDataDir());
        setenv("XDG_CACHE_HOME", getCacheDir());
        setenv("TMPDIR", getCacheDir());
        // GTK unpacks it there, but fontconfig looks only where it was built to.
        setenv("FONTCONFIG_PATH", new File(getFilesDir(), "etc/fonts"));
        File certificates = new File(getNoBackupFilesDir(), "ca-certificates.pem");
        if (writeCertificates(certificates)) {
            setenv("SSL_CERT_FILE", certificates);
        }
        // Platform's native methods are in here. GTK opens the same library again later.
        System.loadLibrary("transom");
        Platform.start(this);
        super.onCreate();
    }

    private static void setenv(String name, File value) {
        try {
            Os.setenv(name, value.getPath(), true);
        } catch (ErrnoException e) {
            Log.e(Platform.TAG, "setenv " + name, e);
        }
    }

    /**
     * The system's CA certificates as a PEM file, which OpenSSL can read: Android's own
     * files are named by a hash OpenSSL no longer uses. As for other apps, the ones the
     * user added don't count. Written at each start, because the user can turn off a CA.
     */
    private static boolean writeCertificates(File file) {
        File next = new File(file.getPath() + ".new");
        try (PrintWriter out = new PrintWriter(next, "US-ASCII")) {
            KeyStore store = KeyStore.getInstance("AndroidCAStore");
            store.load(null, null);
            for (String alias : Collections.list(store.aliases())) {
                if (alias.startsWith("system:")) {
                    byte[] der = store.getCertificate(alias).getEncoded();
                    out.println("-----BEGIN CERTIFICATE-----");
                    out.print(Base64.encodeToString(der, Base64.DEFAULT));
                    out.println("-----END CERTIFICATE-----");
                }
            }
            if (out.checkError()) {
                throw new IOException("writing " + next);
            }
        } catch (Exception e) {
            Log.e(Platform.TAG, "reading the system's CA certificates", e);
            return false;
        }
        return next.renameTo(file);
    }
}
