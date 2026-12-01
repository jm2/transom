#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""App pass of scripts/input-check.sh: with two tabs open, keys the app or its widgets
have shortcuts for (tab switching, F10) must still reach the focused session. Injects
evdev keys into the local headless mutter via org.gnome.Mutter.RemoteDesktop."""
import time

from gi.repository import Gio, GLib

bus = Gio.bus_get_sync(Gio.BusType.SESSION)


def proxy(path, iface):
    return Gio.DBusProxy.new_sync(bus, 0, None, "org.gnome.Mutter.RemoteDesktop", path, iface)


rd = proxy("/org/gnome/Mutter/RemoteDesktop", "org.gnome.Mutter.RemoteDesktop")
path = rd.call_sync("CreateSession", None, 0, -1).unpack()[0]
s = proxy(path, "org.gnome.Mutter.RemoteDesktop.Session")
s.call_sync("Start", None, 0, -1)
time.sleep(0.3)


def call(method, sig, *args):
    s.call_sync(method, GLib.Variant(sig, args), 0, -1)
    time.sleep(0.03)


def key(code, down):
    call("NotifyKeyboardKeycode", "(ub)", code, down)


def tap(code):
    key(code, True)
    key(code, False)


def chord(mod, code):
    key(mod, True)
    tap(code)
    key(mod, False)


CTRL, ALT = 29, 56
# Warm-up: mutter drops a new virtual keyboard's first event (see inject-keys.py).
tap(42)
# The second link's confirmation was answered by win.confirm-connection; the first
# one's is still open: Alt+O is its Connect button.
chord(ALT, 24)
print("confirmed", flush=True)
time.sleep(7)
# Focus the new session (and the remote probe under the pointer).
call("NotifyPointerMotionRelative", "(dd)", -5000.0, -5000.0)
call("NotifyPointerMotionRelative", "(dd)", 800.0, 500.0)
call("NotifyPointerButton", "(ib)", 0x110, True)
call("NotifyPointerButton", "(ib)", 0x110, False)
time.sleep(0.5)
chord(CTRL, 15)  # Ctrl+Tab
chord(CTRL, 109)  # Ctrl+Page Down
chord(CTRL, 102)  # Ctrl+Home
chord(ALT, 2)  # Alt+1
tap(68)  # F10
tap(45)  # x: still in the same session
s.call_sync("Stop", None, 0, -1)
print("injected")
