// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.jm2.transom;

import android.Manifest;
import android.app.Activity;
import android.app.Application;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.KeyEvent;
import android.view.Window;
import android.view.WindowManager;

import org.gtk.android.ToplevelActivity;

import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Proxy;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.logging.Level;
import java.util.logging.Logger;

/**
 * What Transom needs from Android and GTK doesn't offer. The Rust side is
 * crates/transom-android; it calls the static methods here from the GTK thread.
 */
final class Platform implements Application.ActivityLifecycleCallbacks {
    static final String TAG = "Transom";

    /** Kinds of {@link #event}. */
    static final int LINK = 0, FILE = 1, DISCONNECT = 2;

    private static final Handler ui = new Handler(Looper.getMainLooper());
    private static Application app;
    private static Passwords passwords;
    /** GTK's windows, oldest first. */
    private static final List<Activity> windows = new ArrayList<>();
    /** The window the user last worked in. */
    private static Activity current;
    /** Kept, because a logger nobody holds forgets its level. */
    private static final Logger imeLog = Logger.getLogger("IME Connection");

    /** Gives the Rust side this class. */
    private static native void init();

    /** Something for Transom to do, from any thread. Text is UTF-8. */
    static native void event(int kind, byte[] text, byte[] data);

    /** What to tell Transom once it has a window. */
    private static final List<Runnable> waiting = new ArrayList<>();

    /** A link or file from another app. On the main thread. */
    static void open(int kind, String string, byte[] data) {
        byte[] text = string.getBytes(StandardCharsets.UTF_8);
        if (current != null) {
            event(kind, text, data);
            return;
        }
        // GTK can't make the first window by itself: start its activity, and tell
        // Transom once that has its window.
        waiting.add(() -> event(kind, text, data));
        app.startActivity(app.getPackageManager().getLaunchIntentForPackage(app.getPackageName())
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
    }

    static void start(Application application) {
        app = application;
        // GTK logs everything typed on the on-screen keyboard, passwords included.
        imeLog.setLevel(Level.OFF);
        passwords = new Passwords(application.getSharedPreferences("passwords", Context.MODE_PRIVATE));
        init();
        application.registerActivityLifecycleCallbacks(new Platform());
    }

    // ---- called from Rust --------------------------------------------------------

    /** Keeps the process and its network alive while `count` sessions are connected. */
    private static void setSessions(int count) {
        ui.post(() -> {
            if (count > 0 && Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                ask(Manifest.permission.POST_NOTIFICATIONS);
            }
            SessionService.update(app, count);
        });
    }

    /**
     * Makes the window fill the screen, or puts it back. GTK only hides the system bars,
     * which does nothing for a window on a desktop.
     */
    private static void setFullscreen(boolean on) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            return;
        }
        ui.post(() -> {
            // Android itself refuses to put back what it didn't make fullscreen, but
            // would take a window that already fills the screen out of its place.
            if (current != null && (!on || current.isInMultiWindowMode())) {
                current.requestFullscreenMode(on ? Activity.FULLSCREEN_MODE_REQUEST_ENTER
                        : Activity.FULLSCREEN_MODE_REQUEST_EXIT, null);
            }
        });
    }

    /** Gives Transom the launcher key, Alt+Tab and the like while it has focus. */
    private static void captureKeyboard(boolean on) {
        if (Build.VERSION.SDK_INT < 37) {
            return;
        }
        ui.post(() -> {
            if (current == null) {
                return;
            }
            WindowManager.LayoutParams params = current.getWindow().getAttributes();
            try { // reflection: Transom is compiled against API 36
                WindowManager.LayoutParams.class.getMethod("setKeyboardCaptureEnabled", boolean.class)
                        .invoke(params, on);
                current.getWindow().setAttributes(params);
            } catch (ReflectiveOperationException e) {
                Log.w(TAG, "no keyboard capture", e);
            }
        });
    }

    private static void askForMicrophone() {
        ui.post(() -> ask(Manifest.permission.RECORD_AUDIO));
    }

    private static byte[] lookupPassword(byte[] id) throws Exception {
        return passwords.lookup(new String(id, StandardCharsets.UTF_8));
    }

    private static void storePassword(byte[] id, byte[] password) throws Exception {
        try {
            passwords.store(new String(id, StandardCharsets.UTF_8), password);
        } finally {
            if (password != null) {
                Arrays.fill(password, (byte) 0);
            }
        }
    }

    private static void moveToBack() {
        ui.post(() -> {
            if (current != null) {
                current.moveTaskToBack(true);
            }
        });
    }

    // ---- physical keys -----------------------------------------------------------

    // GDK reports Android's key code, which depends on the keyboard's layout. What RDP
    // needs is the key's position, its scan code: remember it for the last events, enough
    // for a key held down while the GTK thread is busy.
    private static final int[] keyCodes = new int[512], scanCodes = new int[512];
    private static final long[] keyTimes = new long[512];
    private static int nextKey;

    private static synchronized void rememberKey(KeyEvent event) {
        keyCodes[nextKey] = event.getKeyCode();
        scanCodes[nextKey] = event.getScanCode();
        keyTimes[nextKey] = event.getEventTime();
        nextKey = (nextKey + 1) % keyCodes.length;
    }

    /**
     * The scan code (Linux's KEY_*) of a key event GDK reported, or 0 for an on-screen
     * keyboard's. `time` is the low 32 bits of the event's time, as GDK has it.
     */
    private static synchronized int scanCode(int keyCode, int time) {
        for (int i = 1; i <= keyCodes.length; i++) {
            int at = (nextKey - i + keyCodes.length) % keyCodes.length;
            if (keyCodes[at] == keyCode && (int) keyTimes[at] == time) {
                return scanCodes[at];
            }
        }
        return 0;
    }

    // ---- activities --------------------------------------------------------------

    private static final Set<String> asked = new HashSet<>();
    /** Permissions to ask for once the user has answered about the last one. */
    private static final List<String> toAsk = new ArrayList<>();
    /**
     * The window where Android is asking the user about a permission: it drops that
     * window's other requests meanwhile, and the user can be in another window.
     */
    private static Activity asking;

    /** Asks for a permission Transom doesn't have, once each time it runs. */
    private static void ask(String permission) {
        if (current != null
                && current.checkSelfPermission(permission) != PackageManager.PERMISSION_GRANTED
                && asked.add(permission)) {
            toAsk.add(permission);
            askNext();
        }
    }

    private static void askNext() {
        if (asking == null && current != null && !toAsk.isEmpty()) {
            asking = current;
            current.requestPermissions(new String[] {toAsk.remove(0)}, 0);
        }
    }

    @Override
    public void onActivityCreated(Activity activity, Bundle state) {
        if (!(activity instanceof ToplevelActivity)) {
            return;
        }
        Window window = activity.getWindow();
        Window.Callback callback = window.getCallback();
        window.setCallback((Window.Callback) Proxy.newProxyInstance(Platform.class.getClassLoader(),
                new Class<?>[] {Window.Callback.class}, (proxy, method, args) -> {
                    if (method.getName().equals("dispatchKeyEvent")) {
                        rememberKey((KeyEvent) args[0]);
                    } else if (method.getName().equals("onWindowFocusChanged")
                            && (Boolean) args[0]) {
                        // With several windows on the screen, each is resumed: which
                        // one the user is in, only focus tells.
                        current = activity;
                    }
                    try {
                        return method.invoke(callback, args);
                    } catch (InvocationTargetException e) {
                        throw e.getCause();
                    }
                }));
    }

    @Override
    public void onActivityResumed(Activity activity) {
        if (!(activity instanceof ToplevelActivity)) {
            return;
        }
        // GTK gave it its window in onCreate(): Transom can take what was waiting for one.
        if (!windows.contains(activity)) {
            windows.add(activity);
        }
        current = activity;
        waiting.forEach(Runnable::run);
        waiting.clear();
        // Android's question covers the window that asked, which is back once the user
        // has answered.
        if (asking == activity) {
            asking = null;
            SessionService.refresh();
        }
        askNext();
    }

    @Override
    public void onActivityDestroyed(Activity activity) {
        windows.remove(activity);
        if (asking == activity) { // closed before the user answered
            asking = null;
        }
        if (current == activity) {
            current = windows.isEmpty() ? null : windows.get(windows.size() - 1);
        }
    }

    @Override
    public void onActivityStarted(Activity activity) {}

    @Override
    public void onActivityPaused(Activity activity) {}

    @Override
    public void onActivityStopped(Activity activity) {}

    @Override
    public void onActivitySaveInstanceState(Activity activity, Bundle state) {}
}
