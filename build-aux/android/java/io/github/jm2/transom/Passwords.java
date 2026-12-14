// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.jm2.transom;

import android.content.SharedPreferences;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.Base64;

import java.security.GeneralSecurityException;
import java.security.Key;
import java.security.KeyStore;
import java.util.Arrays;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.spec.GCMParameterSpec;

/**
 * Saved passwords, in the app's private preferences: each one encrypted with AES-GCM, by a
 * key that Android's Keystore made and never gives out. The connection's ID goes into the
 * authentication, so one connection's entry isn't accepted as another's.
 */
final class Passwords {
    private static final String KEYSTORE = "AndroidKeyStore", KEY = "passwords";
    private static final String CIPHER = "AES/GCM/NoPadding";
    private static final int NONCE = 12, TAG_BITS = 128;

    private final SharedPreferences entries;

    Passwords(SharedPreferences entries) {
        this.entries = entries;
    }

    /** The password, or null if none is saved. */
    byte[] lookup(String id) throws Exception {
        String entry = entries.getString(id, null);
        Key key = existingKey();
        if (entry == null || key == null) { // moved to another device, without the key
            return null;
        }
        byte[] data = Base64.decode(entry, Base64.NO_WRAP);
        Cipher cipher = Cipher.getInstance(CIPHER);
        cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(TAG_BITS, data, 0, NONCE));
        cipher.updateAAD(id.getBytes("UTF-8"));
        return cipher.doFinal(data, NONCE, data.length - NONCE);
    }

    /** Saves the password, or forgets it when it's null. */
    synchronized void store(String id, byte[] password) throws Exception {
        SharedPreferences.Editor edit = entries.edit();
        if (password == null) {
            edit.remove(id);
        } else {
            Key key = existingKey();
            Cipher cipher = Cipher.getInstance(CIPHER);
            cipher.init(Cipher.ENCRYPT_MODE, key != null ? key : newKey());
            cipher.updateAAD(id.getBytes("UTF-8"));
            byte[] nonce = cipher.getIV(); // the Keystore's own, never used twice
            byte[] data = Arrays.copyOf(nonce, NONCE + cipher.getOutputSize(password.length));
            cipher.doFinal(password, 0, password.length, data, NONCE);
            edit.putString(id, Base64.encodeToString(data, Base64.NO_WRAP));
        }
        if (!edit.commit()) {
            throw new GeneralSecurityException("the passwords couldn't be written");
        }
    }

    private static Key existingKey() throws Exception {
        KeyStore store = KeyStore.getInstance(KEYSTORE);
        store.load(null);
        return store.getKey(KEY, null);
    }

    private static Key newKey() throws Exception {
        KeyGenerator generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE);
        generator.init(new KeyGenParameterSpec.Builder(KEY,
                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build());
        return generator.generateKey();
    }
}
