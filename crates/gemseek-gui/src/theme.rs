//! Native GNOME Libadwaita Dark (Blue Accent) × Zed design system for `gemseek-gui`.
//! Uses the user's installed `Adwaita Sans` and `Adwaita Mono` fonts, clean cool-slate
//! elevation surfaces, high-contrast typography, and restrained Adwaita blue accents.

use gpui::{
    AnyElement, Div, FontWeight, IntoElement, ParentElement, Rgba, SharedString, Styled, div, px,
    rgb,
};

pub const FONT_UI: &str = "Adwaita Sans";
pub const FONT_MONO: &str = "Adwaita Mono";

// Surfaces — authentic Libadwaita Dark cool charcoal elevation
pub const BG_WINDOW: u32 = 0x1E1E22;
pub const BG_SIDEBAR: u32 = 0x242429;
pub const BG_CARD: u32 = 0x2A2A31;
pub const BG_INPUT: u32 = 0x16161A;
pub const BG_ELEVATED: u32 = 0x303038;
pub const BG_HOVER: u32 = 0x35353F;
pub const BG_SELECTED: u32 = 0x283A52;

// Hairlines & borders
pub const BORDER: u32 = 0x33333C;
pub const BORDER_STRONG: u32 = 0x464654;

// High-contrast ink hierarchy
pub const TEXT_PRIMARY: u32 = 0xF5F5F7;
pub const TEXT_SECONDARY: u32 = 0xB8B8C4;
pub const TEXT_MUTED: u32 = 0x868694;

// GNOME Adwaita Blue accent + semantic tones
pub const ACCENT: u32 = 0x3584E4;
pub const ACCENT_HOVER: u32 = 0x4A94ED;
pub const ACCENT_TEXT: u32 = 0x78AEED;
pub const ACCENT_TINT: u32 = 0x20344D;
pub const STATUS_OK: u32 = 0x57E389;
pub const STATUS_WARN: u32 = 0xF5C211;
pub const STATUS_ERR: u32 = 0xF66151;
pub const CLOSE_HOVER: u32 = 0xC01C28;

pub fn c(hex: u32) -> Rgba {
    rgb(hex)
}

/// Subtle per-modality accent dot/text color (muted Libadwaita palette).
pub fn kind_color(kind: &str) -> u32 {
    match kind {
        "code" => 0x78AEED,
        "doc" => 0x99C1F1,
        "pdf" => 0xF66151,
        "image" => 0xDC8ADD,
        "audio" => 0x57E389,
        "video" => 0xFFA348,
        _ => 0x9A99A6,
    }
}

pub fn hairline_h() -> Div {
    div().w_full().h(px(1.0)).bg(c(BORDER)).flex_shrink_0()
}

pub fn hairline_v() -> Div {
    div().h_full().w(px(1.0)).bg(c(BORDER)).flex_shrink_0()
}

pub fn status_dot(color_hex: u32) -> Div {
    div()
        .w(px(7.0))
        .h(px(7.0))
        .rounded_full()
        .bg(c(color_hex))
        .flex_shrink_0()
}

pub fn kind_dot(kind: &str) -> Div {
    status_dot(kind_color(kind))
}

pub fn kind_badge(label: &str) -> Div {
    let col = kind_color(label);
    div()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .bg(c(BG_ELEVATED))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .flex_shrink_0()
        .child(
            div()
                .w(px(5.0))
                .h(px(5.0))
                .rounded_full()
                .bg(c(col))
                .flex_shrink_0(),
        )
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c(TEXT_SECONDARY))
                .child(label.to_ascii_uppercase()),
        )
}

pub fn keycap(key: &str) -> Div {
    div()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(4.0))
        .bg(c(BG_ELEVATED))
        .border_1()
        .border_color(c(BORDER_STRONG))
        .font_family(FONT_MONO)
        .text_size(px(10.5))
        .text_color(c(TEXT_SECONDARY))
        .flex_shrink_0()
        .child(key.to_string())
}

pub fn key_hint(key: &str, label: &str) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(keycap(key))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(c(TEXT_MUTED))
                .child(label.to_string()),
        )
        .into_any_element()
}

pub fn section_heading(title: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c(TEXT_SECONDARY))
        .child(title.into())
}

pub fn progress_bar(ratio: f32, bar_color: u32) -> Div {
    let clamped = ratio.clamp(0.0, 1.0);
    div()
        .w_full()
        .h(px(6.0))
        .rounded_full()
        .bg(c(BG_INPUT))
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .rounded_full()
                .w(gpui::relative(clamped))
                .bg(c(bar_color)),
        )
}

pub fn daemon_status_color(running: bool, state: &str) -> u32 {
    if !running {
        return TEXT_MUTED;
    }
    if state.starts_with("paused") {
        STATUS_WARN
    } else if state == "error" || state == "stopped_unexpectedly" {
        STATUS_ERR
    } else {
        STATUS_OK
    }
}

/// Splits a relative path into `(file_name, parent_dir_display)` for clean scannable rows.
pub fn split_rel_path(rel: &str) -> (String, String) {
    match rel.rsplit_once('/') {
        Some((dir, name)) => (name.to_string(), dir.to_string()),
        None => (rel.to_string(), String::new()),
    }
}
