//! Obsidian design tokens and minimal UI primitives shared by the launcher and full app.

use gpui::{
    AnyElement, Div, FontWeight, IntoElement, ParentElement, Rgba, SharedString, Styled, div, px,
    rgb,
};

pub const BG_CANVAS: u32 = 0x111214;
pub const BG_SURFACE: u32 = 0x17191D;
pub const BG_ELEVATED: u32 = 0x1B1E24;
pub const BG_HOVER: u32 = 0x1E2127;
pub const BG_SELECTED: u32 = 0x232730;
pub const BG_PILL: u32 = 0x1D2027;
pub const BORDER: u32 = 0x262930;
pub const BORDER_STRONG: u32 = 0x353944;
pub const TEXT_PRIMARY: u32 = 0xECEEF2;
pub const TEXT_SECONDARY: u32 = 0x969DA8;
pub const TEXT_MUTED: u32 = 0x656C78;
pub const ACCENT: u32 = 0xE2A857;
pub const ACCENT_DIM: u32 = 0x2F2519;
pub const STATUS_OK: u32 = 0x4EA86A;
pub const STATUS_WARN: u32 = 0xD99B43;
pub const STATUS_ERR: u32 = 0xD15B5B;

pub fn c(hex: u32) -> Rgba {
    rgb(hex)
}

pub fn hairline_h() -> Div {
    div().w_full().h(px(1.0)).bg(c(BORDER)).flex_shrink_0()
}

pub fn hairline_v() -> Div {
    div().h_full().w(px(1.0)).bg(c(BORDER)).flex_shrink_0()
}

pub fn status_dot(color_hex: u32) -> Div {
    div()
        .w(px(6.0))
        .h(px(6.0))
        .rounded_full()
        .bg(c(color_hex))
        .flex_shrink_0()
}

pub fn kind_badge(label: &str) -> Div {
    div()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(3.0))
        .bg(c(BG_PILL))
        .border_1()
        .border_color(c(BORDER))
        .text_size(px(10.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(TEXT_SECONDARY))
        .flex_shrink_0()
        .child(label.to_ascii_uppercase())
}

pub fn keycap(key: &str) -> Div {
    div()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(3.0))
        .bg(c(BG_ELEVATED))
        .border_1()
        .border_color(c(BORDER_STRONG))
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
        .gap(px(5.0))
        .child(keycap(key))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(c(TEXT_MUTED))
                .child(label.to_string()),
        )
        .into_any_element()
}

pub fn section_heading(title: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c(TEXT_MUTED))
        .child(title.into())
}

pub fn progress_bar(ratio: f32, bar_color: u32) -> Div {
    let clamped = ratio.clamp(0.0, 1.0);
    div()
        .w_full()
        .h(px(5.0))
        .rounded(px(2.5))
        .bg(c(BG_PILL))
        .border_1()
        .border_color(c(BORDER))
        .overflow_hidden()
        .child(
            div()
                .h_full()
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
