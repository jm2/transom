// SPDX-License-Identifier: Apache-2.0
//! Windows: the physical key behind each GDK key event. A display message filter
//! records every key message's scancode as GDK is about to translate it; the view
//! takes them back as the key events arrive ([`WindowsKeyLog`]).

use std::cell::RefCell;

use gdk4_win32::{Win32Display, Win32DisplayFilterHandle, Win32MessageFilterReturn};
use gtk::gdk;
use gtk::prelude::*;
use transom_view_core::winkeys::{Taken, WindowsKeyLog};

thread_local! {
    static LOG: RefCell<WindowsKeyLog> = RefCell::new(WindowsKeyLog::default());
    /// Installed once, for the life of the process.
    static FILTER: RefCell<Option<Win32DisplayFilterHandle>> = const { RefCell::new(None) };
}

/// Start recording `display`'s key messages (once; later calls do nothing).
pub(crate) fn watch(display: &gdk::Display) {
    let Some(display) = display.downcast_ref::<Win32Display>() else {
        return;
    };
    FILTER.with_borrow_mut(|filter| {
        if filter.is_none() {
            *filter = Some(display.add_filter(|_, msg, _| {
                LOG.with_borrow_mut(|log| {
                    log.message(msg.message, msg.wParam.0, msg.lParam.0, msg.time)
                });
                Win32MessageFilterReturn::Continue
            }));
        }
    });
}

/// The view gained focus (see [`WindowsKeyLog::forget_held`]).
pub(crate) fn forget_held() {
    LOG.with_borrow_mut(WindowsKeyLog::forget_held);
}

/// The key behind a GDK key event (see [`WindowsKeyLog::take`]).
pub(crate) fn take(keycode: u32, down: bool, time: u32) -> Taken {
    LOG.with_borrow_mut(|log| log.take(keycode, down, time))
}
