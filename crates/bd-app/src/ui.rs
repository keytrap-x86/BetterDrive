//! BetterDrive UI component kit: unified buttons (with pointer cursors and
//! consistent hover plates), recessed segmented controls, filter toggles, cards,
//! settings rows, status pills, and empty states.

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonCustomVariant, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    switch::Switch,
    v_flex, Disableable as _, Icon, Sizable as _,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, App, Div, ElementId, FocusHandle, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window,
};

use crate::theme::Tokens;

/// Extension adding disabled-aware pointer cursor ergonomics to `gpui-component` buttons.
pub trait ButtonCursorExt: Sized {
    /// Marks the button disabled when `disabled` is true, and applies a pointer
    /// cursor when interactive or the default cursor when disabled.
    fn disabled_cursor(self, disabled: bool) -> Self;
}

impl ButtonCursorExt for Button {
    fn disabled_cursor(self, disabled: bool) -> Self {
        self.disabled(disabled)
            .when(!disabled, |b| b.cursor_pointer())
            .when(disabled, |b| b.cursor_default())
    }
}

/// Primary call-to-action button (compact toolbar / row size).
/// Use sparingly: one primary action per section or confirmation flow.
pub fn btn_primary(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .primary()
        .small()
        .px_3()
        .rounded(px(7.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Primary call-to-action button (standard size for onboarding / setup steps).
pub fn btn_primary_lg(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .primary()
        .px_4()
        .rounded(px(8.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Standard bordered secondary action button (settings rows, hero actions, cancel).
pub fn btn_secondary(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .small()
        .px_3()
        .rounded(px(7.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Full-height bordered secondary button (e.g. sidebar "Add an account" CTA).
pub fn btn_secondary_lg(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .px_3()
        .rounded(px(8.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Returns a stable per-element keyboard [`FocusHandle`] keyed by `id`.
pub fn focus_handle(id: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> FocusHandle {
    window
        .use_keyed_state(id, cx, |_, cx| cx.focus_handle())
        .read(cx)
        .clone()
}

/// Quiet inline / toolbar action button: muted ink at rest so it recedes below primary copy,
/// stepping up to crisp foreground + hover pill on hover in both light and dark modes.
pub fn btn_ghost(id: impl Into<ElementId>, tokens: Tokens, cx: &App) -> Button {
    let variant = ButtonCustomVariant::new(cx)
        .color(gpui_kit::transparent_black())
        .foreground(tokens.muted)
        .hover(tokens.hover_subtle)
        .hover_foreground(tokens.fg)
        .active(tokens.active_subtle);
    Button::new(id)
        .custom(variant)
        .small()
        .px_2p5()
        .rounded(px(7.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Destructive confirmation button (unlink, remove folder).
pub fn btn_danger(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .danger()
        .small()
        .px_3()
        .rounded(px(7.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Compact square icon-only trigger (row ellipsis, add account `+`, chip dismiss `×`).
pub fn btn_icon(id: impl Into<ElementId>, icon: IconName) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .rounded(px(6.))
        .icon(Icon::new(icon))
        .cursor_pointer()
}

/// Wraps a `Switch` so hovering it presents a pointer cursor.
pub fn switch_control(switch: Switch) -> Div {
    div().flex_none().cursor_pointer().child(switch)
}

/// Wraps a `Checkbox` with disabled-aware pointer cursor.
pub fn checkbox_control(checkbox: Checkbox, disabled: bool) -> Div {
    div()
        .flex_none()
        .when(!disabled, |d| d.cursor_pointer())
        .when(disabled, |d| d.cursor_default())
        .child(checkbox)
}

/// Recessed-track segmented control used consistently across page tabs,
/// list filters, appearance, and language selectors. Fully keyboard focusable
/// with Tab, Enter/Space activation, and a `:focus-visible` ring.
pub fn segmented<F>(
    id: &'static str,
    options: Vec<(&'static str, SharedString)>,
    active_index: usize,
    tokens: Tokens,
    window: &mut Window,
    cx: &mut App,
    on_select: F,
) -> impl IntoElement
where
    F: Fn(usize, &mut Window, &mut App) + 'static,
{
    let on_select = std::rc::Rc::new(on_select);
    let mut track = h_flex()
        .id(id)
        .p(px(2.))
        .gap(px(2.))
        .items_center()
        .rounded(px(8.))
        .bg(tokens.segment_track)
        .border_1()
        .border_color(tokens.border_subtle);

    for (index, (opt_id, label)) in options.into_iter().enumerate() {
        let active = index == active_index;
        let click_handler = std::rc::Rc::clone(&on_select);
        let key_handler = std::rc::Rc::clone(&on_select);
        let fh = focus_handle(opt_id, window, cx);
        track = track.child(
            h_flex()
                .id(opt_id)
                .h(px(24.))
                .px_2p5()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .border_1()
                .text_xs()
                .whitespace_nowrap()
                .cursor_pointer()
                .track_focus(&fh)
                .tab_stop(true)
                .when(active, |pill| {
                    pill.bg(tokens.surface)
                        .border_color(tokens.border)
                        .text_color(tokens.fg)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |pill| {
                    pill.border_color(gpui_kit::transparent_black())
                        .text_color(tokens.muted)
                        .font_weight(FontWeight::MEDIUM)
                        .hover(|s| s.bg(tokens.hover_subtle).text_color(tokens.fg))
                        .active(|s| s.bg(tokens.active_subtle))
                })
                .focus_visible(|s| s.border_color(tokens.ring))
                .on_click(move |_, window, cx| click_handler(index, window, cx))
                .on_key_down(move |ev, window, cx| {
                    if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                        key_handler(index, window, cx);
                    }
                })
                .child(label),
        );
    }
    track
}

/// Calm toggleable filter pill (e.g. "This account / All accounts") that signals
/// active filtering with a soft brand tint rather than competing with primary CTAs.
pub fn filter_toggle<F>(
    id: &'static str,
    label: SharedString,
    active: bool,
    tokens: Tokens,
    window: &mut Window,
    cx: &mut App,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&mut Window, &mut App) + 'static,
{
    let handler = std::rc::Rc::new(on_click);
    let key_handler = std::rc::Rc::clone(&handler);
    let fh = focus_handle(id, window, cx);
    h_flex()
        .id(id)
        .h(px(28.))
        .px_2p5()
        .gap_1p5()
        .items_center()
        .rounded(px(8.))
        .border_1()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .cursor_pointer()
        .track_focus(&fh)
        .tab_stop(true)
        .when(active, |pill| {
            pill.bg(tokens.primary_soft)
                .border_color(tokens.primary_border)
                .text_color(tokens.active_text)
                .hover(|s| s.bg(tokens.primary.opacity(if tokens.dark { 0.24 } else { 0.16 })))
                .active(|s| s.bg(tokens.primary.opacity(if tokens.dark { 0.30 } else { 0.22 })))
        })
        .when(!active, |pill| {
            pill.bg(tokens.surface)
                .border_color(tokens.border_strong)
                .text_color(tokens.fg)
                .hover(|s| s.bg(tokens.hover_subtle))
                .active(|s| s.bg(tokens.active_subtle))
        })
        .focus_visible(|s| s.border_color(tokens.ring))
        .on_click(move |_, window, cx| handler(window, cx))
        .on_key_down(move |ev, window, cx| {
            if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                key_handler(window, cx);
            }
        })
        .child(label)
}

/// Compact status pill with a leading dot (e.g. Live / Paused badge in Logs).
pub fn status_pill(dot_color: Hsla, label: SharedString) -> Div {
    h_flex()
        .h(px(26.))
        .gap_1p5()
        .items_center()
        .px_2p5()
        .rounded(px(7.))
        .bg(dot_color.opacity(0.14))
        .child(div().size(px(7.)).flex_none().rounded_full().bg(dot_color))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(dot_color)
                .child(label),
        )
}

/// Elevated surface container for grouped rows, lists, or summaries.
pub fn card(tokens: Tokens) -> Div {
    v_flex()
        .rounded(px(12.))
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.surface)
        .overflow_hidden()
}

/// Anchored hero summary card with subtle depth separation from standard settings cards.
pub fn hero_card(tokens: Tokens) -> Div {
    card(tokens)
        .border_color(if tokens.dark { tokens.border_strong } else { tokens.border })
        .when(!tokens.dark, |c| c.shadow_xs())
}

/// Softly tinted alert card (e.g. write refusals) that visually separates warnings/errors
/// from neutral settings cards without heavy chrome.
pub fn alert_card(tint: Hsla, tokens: Tokens) -> Div {
    card(tokens)
        .border_color(tint.opacity(if tokens.dark { 0.42 } else { 0.30 }))
        .bg(if tokens.dark {
            tokens.surface
        } else {
            tint.opacity(0.035)
        })
}

/// Small uppercase-calm section heading above a card.
pub fn heading(title: SharedString, tokens: Tokens) -> Div {
    h_flex()
        .px_1()
        .gap_2()
        .items_center()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tokens.muted)
        .child(title)
}

/// A heading paired with its card (tighter internal gap than between sections).
pub fn section(heading: Div, card: Div) -> Div {
    v_flex().gap_1p5().child(heading).child(card)
}

/// Square rounded icon tile used across settings rows, activity items, and empty states.
pub fn icon_tile(icon: IconName, tint: Hsla, bg: Hsla, side: f32) -> Div {
    div()
        .size(px(side))
        .flex_none()
        .rounded(px(8.))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .child(Icon::new(icon).small().text_color(tint))
}

/// Groups trailing row/footer buttons together so multi-button pairs wrap as one clean unit.
pub fn actions() -> Div {
    h_flex().flex_none().gap_2().items_center().flex_wrap()
}

/// One standard settings row: calm neutral icon tile, title, optional detail, and trailing control slot.
/// Uses responsive wrapping so narrow windows drop wide controls onto a tidy second line instead of
/// crushing copy into vertical columns.
pub fn row(icon: IconName, title: SharedString, detail: Option<AnyElement>, tokens: Tokens) -> Div {
    h_flex()
        .px_4()
        .py_3()
        .gap_x_3()
        .gap_y_2p5()
        .items_center()
        .flex_wrap()
        .child(
            h_flex()
                .flex_1()
                .min_w(px(210.))
                .gap_3()
                .items_center()
                .child(icon_tile(icon, tokens.icon, tokens.surface_subtle, 32.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                        .children(detail),
                ),
        )
}

/// A settings row whose icon tile carries a semantic state tint (warning, danger, primary).
pub fn tinted_row(icon: IconName, tint: Hsla, title: SharedString, detail: Option<AnyElement>, tokens: Tokens) -> Div {
    let tile_alpha = if tokens.dark { 0.16 } else { 0.11 };
    h_flex()
        .px_4()
        .py_3()
        .gap_x_3()
        .gap_y_2p5()
        .items_center()
        .flex_wrap()
        .child(
            h_flex()
                .flex_1()
                .min_w(px(210.))
                .gap_3()
                .items_center()
                .child(icon_tile(icon, tint, tint.opacity(tile_alpha), 32.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                        .children(detail),
                ),
        )
}

/// Secondary text line inside a settings row.
pub fn detail(value: impl Into<SharedString>, color: Hsla) -> Option<AnyElement> {
    Some(div().text_xs().text_color(color).child(value.into()).into_any_element())
}

/// Secondary text line prefixed with a semantic status dot.
pub fn state_detail(value: SharedString, dot: Hsla, tokens: Tokens) -> Option<AnyElement> {
    Some(
        h_flex()
            .min_w_0()
            .gap_1p5()
            .items_center()
            .text_xs()
            .text_color(tokens.muted)
            .child(div().size(px(7.)).flex_none().rounded_full().bg(dot))
            .child(div().flex_1().min_w_0().truncate().child(value))
            .into_any_element(),
    )
}

/// Inner 1 px hairline divider aligned with settings row text (`16px` pad + `32px` tile + `12px` gap = `60px`).
pub fn divider(tokens: Tokens) -> Div {
    div().h(px(1.)).ml(px(60.)).bg(tokens.border_subtle)
}

/// Standardized empty state layout for lists and feeds.
pub fn empty_state(icon: IconName, title: SharedString, subtitle: SharedString, tokens: Tokens) -> Div {
    h_flex()
        .px_4()
        .py_4()
        .gap_x_3()
        .gap_y_2p5()
        .items_center()
        .flex_wrap()
        .child(
            h_flex()
                .flex_1()
                .min_w(px(210.))
                .gap_3()
                .items_center()
                .child(icon_tile(icon, tokens.icon, tokens.surface_subtle, 32.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                        .child(div().text_xs().text_color(tokens.muted).child(subtitle)),
                ),
        )
}
