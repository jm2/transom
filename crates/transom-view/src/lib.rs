// SPDX-License-Identifier: Apache-2.0
//! `TransomView`: a GTK4 widget that displays and controls one RDP session with
//! pixel-exact HiDPI rendering (PLAN.md §3–§4).
//!
//! ```no_run
//! # use transom_view::TransomView;
//! # fn demo(engine: &dyn transom_view::core::engine::RdpEngine,
//! #         config: transom_view::core::config::SessionConfig) {
//! let view = TransomView::new();
//! view.connect_session(engine, config).unwrap();
//! # }
//! ```

mod clipboard;
#[cfg(target_os = "linux")]
mod dmabuf;
mod tiles;
mod view;
#[cfg(windows)]
mod winkeys;

pub use clipboard::PlatformClipboard;
pub use transom_view_core as core;
pub use view::{PlatformKeyboard, TransomView};

#[cfg(test)]
mod tests {
    /// `core::text::is_deceptive` carries its own table of format characters (the core
    /// crate has no Unicode database): it must cover every control, format, line and
    /// paragraph separator character GLib knows. Fails when a Unicode update adds
    /// format characters the table lacks.
    #[test]
    fn the_display_filter_covers_glibs_format_characters() {
        use gtk::glib::{Unichar, UnicodeType};
        let missed: Vec<String> = (0..=u32::from(char::MAX))
            .filter_map(char::from_u32)
            .filter(|c| {
                matches!(
                    c.unicode_type(),
                    UnicodeType::Control
                        | UnicodeType::Format
                        | UnicodeType::LineSeparator
                        | UnicodeType::ParagraphSeparator
                )
            })
            .filter(|&c| !crate::core::text::is_deceptive(c))
            .map(|c| format!("U+{:04X}", u32::from(c)))
            .collect();
        assert!(missed.is_empty(), "not in text::HIDDEN: {missed:?}");
    }
}
