//! BetterDrive UI component kit: comfortable-height unified buttons, smooth
//! sliding-pill segmented controls, animated switches & vector-drawn checkboxes,
//! filter toggles, cards, settings rows, status pills, and empty states.

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::base::motion::transition;
use gpui_kit::component::{
    button::{Button, ButtonCustomVariant, ButtonVariants as _},
    h_flex, v_flex, Disableable as _, Icon, Sizable as _,
};
use gpui_kit::{
    canvas, div, point, prelude::FluentBuilder as _, px, rems, AnyElement, App, Div, ElementId, FocusHandle,
    FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, PathBuilder, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window,
};

use crate::motion;
use crate::theme::Tokens;

/// Minimum interactive pointer target size in logical pixels per WCAG 2.2 SC 2.5.8
/// (Target Size (Minimum), Level AA).
pub const MIN_POINTER_TARGET_PX: f32 = 24.0;
/// Left inset for inner card hairline dividers (`16px` pad + `16px` icon + `12px` gap).
pub const DIVIDER_INSET_PX: f32 = 44.0;
/// Height of compact tinted status pills (e.g. Live / Paused).
pub const STATUS_PILL_HEIGHT_PX: f32 = 28.0;
/// Inner padding of the recessed segmented control track.
pub const SEGMENTED_TRACK_PAD_PX: f32 = 3.0;
/// Outer corner radius of the recessed segmented control track.
pub const SEGMENTED_TRACK_RADIUS_PX: f32 = 9.0;
/// Minimum equal width for a segmented control option.
#[cfg(test)]
pub const SEGMENTED_MIN_WIDTH_PX: f32 = 64.0;
/// Maximum equal width for a segmented control option.
#[cfg(test)]
pub const SEGMENTED_MAX_WIDTH_PX: f32 = 118.0;
/// Horizontal gap between adjacent options inside a segmented control track.
pub const SEGMENTED_GAP_PX: f32 = 2.0;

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

/// Samples a one-shot ease-out entrance (`0.0 -> 1.0`) started at `started_at`, requesting
/// animation frames only while running (0% CPU at rest; instant `1.0` under OS Reduce Motion).
pub fn sample_entrance(started_at: Instant, duration_ms: u64, window: &mut Window, cx: &App) -> f32 {
    if cx.reduce_motion() {
        return 1.0;
    }
    let raw = (started_at.elapsed().as_secs_f32() / (duration_ms as f32 / 1000.0)).clamp(0.0, 1.0);
    if raw < 1.0 {
        window.request_animation_frame();
    }
    1.0 - (1.0 - raw).powi(4)
}

/// Primary call-to-action button (comfortable 2rem / 32px height at 100%).
/// Use sparingly: one primary action per section or confirmation flow.
pub fn btn_primary(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .primary()
        .h(rems(2.0))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .px_3p5()
        .rounded(px(8.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Primary call-to-action button (standard size for onboarding / setup steps).
pub fn btn_primary_lg(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .primary()
        .h(rems(2.25))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .px_4()
        .rounded(px(8.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Standard bordered secondary action button (comfortable 2rem / 32px height at 100%).
pub fn btn_secondary(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .h(rems(2.0))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .px_3p5()
        .rounded(px(8.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Full-height bordered secondary button.
#[allow(dead_code)]
pub fn btn_secondary_lg(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .h(rems(2.25))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .px_3p5()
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

/// Quiet inline / toolbar action button (30px height): muted ink at rest so it recedes below
/// primary copy, stepping up to crisp foreground + hover pill on hover in both light and dark modes.
pub fn btn_ghost(id: impl Into<ElementId>, tokens: Tokens, cx: &App) -> Button {
    let variant = ButtonCustomVariant::new(cx)
        .color(gpui_kit::transparent_black())
        .foreground(tokens.muted)
        .hover(tokens.hover_subtle)
        .hover_foreground(tokens.fg)
        .active(tokens.active_subtle);
    Button::new(id)
        .custom(variant)
        .h(rems(1.875))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .px_3()
        .rounded(px(8.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Destructive confirmation button (comfortable 2rem / 32px height at 100%).
pub fn btn_danger(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .danger()
        .h(rems(2.0))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .px_3p5()
        .rounded(px(8.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
}

/// Comfortable square icon-only trigger (1.875rem / 30px at 100%; use [`btn_icon_compact`] for compact 24px slots).
/// Requires a localized `label` attached as a tooltip so every icon-only control has a visible label.
pub fn btn_icon(id: impl Into<ElementId>, icon: IconName, label: impl Into<SharedString>) -> Button {
    Button::new(id)
        .ghost()
        .size(rems(1.875))
        .min_w(px(MIN_POINTER_TARGET_PX))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .rounded(px(8.))
        .icon(Icon::new(icon))
        .tooltip(label)
        .cursor_pointer()
}

/// Compact square icon-only trigger guaranteeing a minimum 24×24px WCAG 2.2 SC 2.5.8
/// interactive hit area around a compact inner icon plate, with a required tooltip label.
pub fn btn_icon_compact(id: impl Into<ElementId>, icon: IconName, label: impl Into<SharedString>) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .min_w(px(MIN_POINTER_TARGET_PX))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .size(rems(1.5))
        .rounded(px(6.))
        .icon(Icon::new(icon))
        .tooltip(label)
        .cursor_pointer()
}

/// Compact interactive chip guaranteeing a minimum 24×24px WCAG 2.2 SC 2.5.8 hit target,
/// with keyboard focus, Tab stop, Enter/Space activation, and focus-visible ring.
#[allow(dead_code)]
pub fn compact_chip<F>(
    id: impl Into<ElementId>,
    tokens: Tokens,
    window: &mut Window,
    cx: &mut App,
    on_activate: F,
) -> Stateful<Div>
where
    F: Fn(&mut Window, &mut App) + 'static,
{
    let el_id: ElementId = id.into();
    let fh = focus_handle(el_id.clone(), window, cx);
    let handler = std::rc::Rc::new(on_activate);
    let key_handler = std::rc::Rc::clone(&handler);
    h_flex()
        .id(el_id)
        .min_w(px(MIN_POINTER_TARGET_PX))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .px_1p5()
        .gap_1()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .cursor_pointer()
        .track_focus(&fh)
        .tab_stop(true)
        .focus_visible(|s| s.border_color(tokens.ring))
        .on_click(move |_, window, cx| handler(window, cx))
        .on_key_down(move |ev, window, cx| {
            if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                key_handler(window, cx);
            }
        })
}

/// Smooth animated toggle switch (160ms ease-out thumb glide + track color interpolation;
/// snaps immediately under OS Reduce Motion; full keyboard Tab + Enter/Space support).
pub fn animated_switch<F>(
    id: impl Into<ElementId>,
    checked: bool,
    disabled: bool,
    tokens: Tokens,
    window: &mut Window,
    cx: &mut App,
    on_toggle: F,
) -> impl IntoElement
where
    F: Fn(bool, &mut Window, &mut App) + 'static,
{
    let el_id: ElementId = id.into();
    let progress = transition(
        (el_id.clone(), "switch-p"),
        if checked { 1.0_f32 } else { 0.0_f32 },
        motion::spatial(Duration::from_millis(160)),
        window,
        cx,
    );
    let off_track = tokens.switch_off;
    let on_track = tokens.primary;
    let track_bg = Hsla {
        h: off_track.h + (on_track.h - off_track.h) * progress,
        s: off_track.s + (on_track.s - off_track.s) * progress,
        l: off_track.l + (on_track.l - off_track.l) * progress,
        a: if disabled { 0.55 } else { 1.0 },
    };
    let thumb_x = 2.0 + progress * 16.0;
    let fh = focus_handle(el_id.clone(), window, cx);
    let cb = std::rc::Rc::new(on_toggle);
    let key_cb = std::rc::Rc::clone(&cb);
    div()
        .id(el_id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .min_w(px(38.))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .rounded_full()
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .track_focus(&fh)
        .tab_stop(!disabled)
        .focus_visible(|s| s.border_color(tokens.ring))
        .when(!disabled, |el| {
            el.cursor_pointer()
                .on_click(move |_, window, cx| cb(!checked, window, cx))
                .on_key_down(move |ev, window, cx| {
                    if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                        key_cb(!checked, window, cx);
                    }
                })
        })
        .when(disabled, |el| el.cursor_default())
        .child(
            div()
                .relative()
                .flex_none()
                .w(px(38.))
                .h(px(22.))
                .rounded_full()
                .bg(track_bg)
                .child(
                    div()
                        .absolute()
                        .top(px(2.))
                        .left(px(thumb_x))
                        .size(px(18.))
                        .rounded_full()
                        .bg(gpui_kit::white())
                        .shadow_xs(),
                ),
        )
}

/// Smooth animated checkbox whose checkmark draws itself in stroke-by-stroke on check
/// and undraws in reverse on uncheck (180ms ease-out; snaps under OS Reduce Motion).
#[allow(clippy::too_many_arguments)]
pub fn animated_checkbox<F>(
    id: impl Into<ElementId>,
    checked: bool,
    disabled: bool,
    label: Option<SharedString>,
    tokens: Tokens,
    window: &mut Window,
    cx: &mut App,
    on_toggle: F,
) -> impl IntoElement
where
    F: Fn(bool, &mut Window, &mut App) + 'static,
{
    let el_id: ElementId = id.into();
    let progress = transition(
        (el_id.clone(), "chk-draw"),
        if checked { 1.0_f32 } else { 0.0_f32 },
        motion::spatial(motion::DURATION_NORMAL),
        window,
        cx,
    );

    let box_bg = tokens.primary.opacity(progress);
    let border_col = Hsla {
        h: tokens.border_strong.h + (tokens.primary.h - tokens.border_strong.h) * progress,
        s: tokens.border_strong.s + (tokens.primary.s - tokens.border_strong.s) * progress,
        l: tokens.border_strong.l + (tokens.primary.l - tokens.border_strong.l) * progress,
        a: 1.0,
    };

    let check_canvas = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            if progress <= 0.02 {
                return;
            }
            let x0: f32 = bounds.origin.x.into();
            let y0: f32 = bounds.origin.y.into();
            let w: f32 = bounds.size.width.into();
            let h: f32 = bounds.size.height.into();
            let p0 = (x0 + w * 0.23, y0 + h * 0.52);
            let p1 = (x0 + w * 0.42, y0 + h * 0.71);
            let p2 = (x0 + w * 0.77, y0 + h * 0.31);
            const SPLIT: f32 = 0.36;

            let mut stroke = PathBuilder::stroke(px(2.0));
            stroke.move_to(point(px(p0.0), px(p0.1)));
            if progress <= SPLIT {
                let u = (progress / SPLIT).clamp(0.0, 1.0);
                stroke.line_to(point(px(p0.0 + (p1.0 - p0.0) * u), px(p0.1 + (p1.1 - p0.1) * u)));
            } else {
                stroke.line_to(point(px(p1.0), px(p1.1)));
                let u = ((progress - SPLIT) / (1.0 - SPLIT)).clamp(0.0, 1.0);
                stroke.line_to(point(px(p1.0 + (p2.0 - p1.0) * u), px(p1.1 + (p2.1 - p1.1) * u)));
            }
            if let Ok(path) = stroke.build() {
                window.paint_path(path, gpui_kit::white().opacity((progress * 1.4).min(1.0)));
            }
        },
    )
    .size_full();

    let has_label = label.is_some();
    let fh = focus_handle(el_id.clone(), window, cx);
    let cb = std::rc::Rc::new(on_toggle);
    let key_cb = std::rc::Rc::clone(&cb);
    h_flex()
        .id(el_id)
        .gap_2()
        .items_center()
        .min_w(px(MIN_POINTER_TARGET_PX))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .when(!has_label, |el| el.justify_center())
        .rounded(px(6.))
        .p(px(2.))
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .track_focus(&fh)
        .tab_stop(!disabled)
        .focus_visible(|s| s.border_color(tokens.ring))
        .when(disabled, |el| el.opacity(0.55).cursor_default())
        .when(!disabled, |el| {
            el.cursor_pointer()
                .on_click(move |_, window, cx| cb(!checked, window, cx))
                .on_key_down(move |ev, window, cx| {
                    if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                        key_cb(!checked, window, cx);
                    }
                })
        })
        .child(
            div()
                .size(px(18.))
                .flex_none()
                .rounded(px(5.))
                .border_1()
                .border_color(border_col)
                .bg(box_bg)
                .child(check_canvas),
        )
        .when_some(label, |row, text| {
            row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(tokens.fg)
                    .truncate()
                    .child(text),
            )
        })
}

const SEGMENT_MIN_W: f32 = 52.0;
const SEGMENT_MAX_W: f32 = 156.0;
const SEGMENT_GAP: f32 = SEGMENTED_GAP_PX;

fn segment_width_for_label(label: &str) -> f32 {
    let chars = label.chars().count();
    ((chars as f32) * 7.6 + 24.0).clamp(SEGMENT_MIN_W, SEGMENT_MAX_W)
}

fn segment_pill_geometry(widths: &[f32], active_index: usize, gap: f32) -> (f32, f32) {
    if widths.is_empty() {
        return (0.0, 0.0);
    }
    let clamped = active_index.min(widths.len() - 1);
    let x = widths[..clamped].iter().sum::<f32>() + (clamped as f32) * gap;
    (x, widths[clamped])
}

/// Computes the equal per-segment width (clamped to `64.0..=118.0` px) from option labels.
#[cfg(test)]
pub fn segmented_width(labels: &[&str]) -> f32 {
    let max_chars = labels.iter().map(|l| l.chars().count()).max().unwrap_or(4);
    ((max_chars as f32) * 7.6 + 24.0).clamp(SEGMENTED_MIN_WIDTH_PX, SEGMENTED_MAX_WIDTH_PX)
}

/// Computes the total outer width of a segmented control (track padding, 1px borders,
/// inter-segment gaps, and equal option widths).
#[cfg(test)]
pub fn segmented_total_width(labels: &[&str]) -> f32 {
    let count = labels.len();
    let seg_w = segmented_width(labels);
    let gaps = count.saturating_sub(1) as f32 * SEGMENTED_GAP_PX;
    count as f32 * seg_w + gaps + 2.0 * SEGMENTED_TRACK_PAD_PX + 2.0
}

/// Recessed-track segmented control with a smooth horizontal sliding pill indicator
/// (180ms strong ease-out, interruptible mid-flight, instant under OS Reduce Motion,
/// full keyboard focus + Enter/Space support).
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
    let rem_px: f32 = window.rem_size().into();
    let scale = crate::scale::scale_from_rem(rem_px);
    let max_chars = options.iter().map(|(_, l)| l.chars().count()).max().unwrap_or(4);
    let (_, seg_h) = crate::scale::segmented_geometry(max_chars, rem_px);
    let widths: Vec<f32> = options
        .iter()
        .map(|(_, l)| (segment_width_for_label(l) * scale).ceil())
        .collect();
    segmented_sized(id, options, active_index, &widths, seg_h, tokens, window, cx, on_select)
}

/// Recessed-track segmented control with explicit per-segment widths and height.
#[allow(clippy::too_many_arguments)]
pub fn segmented_sized<F>(
    id: &'static str,
    options: Vec<(&'static str, SharedString)>,
    active_index: usize,
    widths: &[f32],
    seg_h: f32,
    tokens: Tokens,
    window: &mut Window,
    cx: &mut App,
    on_select: F,
) -> impl IntoElement
where
    F: Fn(usize, &mut Window, &mut App) + 'static,
{
    let on_select = std::rc::Rc::new(on_select);
    let pad = SEGMENTED_TRACK_PAD_PX;
    let gap = SEGMENT_GAP;
    let (target_x, target_w) = segment_pill_geometry(widths, active_index, gap);
    let pill_x = transition(
        (id, "pill-x"),
        target_x,
        motion::spatial(motion::DURATION_NORMAL),
        window,
        cx,
    );
    let pill_w = transition(
        (id, "pill-w"),
        target_w,
        motion::spatial(motion::DURATION_NORMAL),
        window,
        cx,
    );

    let radius = (seg_h * 0.25).clamp(5.0, 7.0);
    let sliding_pill = div()
        .absolute()
        .top(px(pad))
        .left(px(pad + pill_x))
        .w(px(pill_w))
        .h(px(seg_h))
        .rounded(px(radius))
        .bg(tokens.surface)
        .border_1()
        .border_color(tokens.border)
        .when(!tokens.dark, |el| el.shadow_xs());

    let mut row = h_flex().relative().gap(px(gap)).items_center();
    for (index, ((opt_id, label), &seg_w)) in options.into_iter().zip(widths.iter()).enumerate() {
        let active = index == active_index;
        let click_handler = std::rc::Rc::clone(&on_select);
        let key_handler = std::rc::Rc::clone(&on_select);
        let fh = focus_handle(opt_id, window, cx);
        row = row.child(
            h_flex()
                .id(opt_id)
                .w(px(seg_w))
                .h(px(seg_h))
                .px_2()
                .overflow_hidden()
                .items_center()
                .justify_center()
                .rounded(px(radius))
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .text_xs()
                .whitespace_nowrap()
                .cursor_pointer()
                .track_focus(&fh)
                .tab_stop(true)
                .when(active, |pill| {
                    pill.text_color(tokens.fg).font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |pill| {
                    pill.text_color(tokens.muted)
                        .font_weight(FontWeight::MEDIUM)
                        .hover(|s| s.text_color(tokens.fg))
                })
                .focus_visible(|s| s.border_color(tokens.ring))
                .on_click(move |_, window, cx| click_handler(index, window, cx))
                .on_key_down(move |ev, window, cx| {
                    if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                        key_handler(index, window, cx);
                    }
                })
                .child(div().min_w_0().truncate().child(label)),
        );
    }

    div()
        .id(id)
        .relative()
        .p(px(pad))
        .rounded(px(SEGMENTED_TRACK_RADIUS_PX))
        .bg(tokens.segment_track)
        .border_1()
        .border_color(tokens.border_subtle)
        .child(sliding_pill)
        .child(row)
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
        .h(rems(2.0))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .px_3()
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

/// Interactive accordion / disclosure header with leading icon, truncated title and summary,
/// chevron indicator, visible focus ring without layout shift, and Enter/Space keyboard toggle.
#[allow(clippy::too_many_arguments)]
pub fn disclosure_header<F>(
    id: impl Into<ElementId>,
    icon: IconName,
    title: SharedString,
    summary: SharedString,
    open: bool,
    round_top: bool,
    tokens: Tokens,
    window: &mut Window,
    cx: &mut App,
    on_toggle: F,
) -> impl IntoElement
where
    F: Fn(&mut Window, &mut App) + 'static,
{
    let el_id: ElementId = id.into();
    let fh = focus_handle(el_id.clone(), window, cx);
    let handler = std::rc::Rc::new(on_toggle);
    let key_handler = std::rc::Rc::clone(&handler);
    h_flex()
        .id(el_id)
        .px_4()
        .py_3()
        .gap_3()
        .items_center()
        .cursor_pointer()
        .when(round_top, |el| el.rounded_t(px(11.)))
        .when(!open, |el| el.rounded_b(px(11.)))
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .track_focus(&fh)
        .tab_stop(true)
        .hover(|s| s.bg(tokens.row_hover))
        .focus_visible(|s| s.border_color(tokens.ring))
        .child(Icon::new(icon).small().flex_none().text_color(tokens.icon))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .truncate()
                .child(title),
        )
        .child(
            div()
                .max_w(px(260.))
                .text_xs()
                .text_color(tokens.muted)
                .truncate()
                .child(summary),
        )
        .child(
            Icon::new(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .xsmall()
            .flex_none()
            .text_color(tokens.muted),
        )
        .on_click(move |_, window, cx| handler(window, cx))
        .on_key_down(move |ev, window, cx| {
            if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                key_handler(window, cx);
            }
        })
}

/// Interactive sidebar telemetry legend chip with a 5.5px colored dot, monospace value,
/// subtle metric caption underneath, visible focus ring without layout shift, and
/// Enter/Space keyboard toggle.
#[allow(clippy::too_many_arguments)]
pub fn telemetry_chip<F>(
    id: impl Into<ElementId>,
    color: Hsla,
    label: impl Into<SharedString>,
    caption: impl Into<SharedString>,
    selected: bool,
    dimmed: bool,
    compact: bool,
    tokens: Tokens,
    window: &mut Window,
    cx: &mut App,
    on_toggle: F,
) -> impl IntoElement
where
    F: Fn(&mut Window, &mut App) + 'static,
{
    let el_id: ElementId = id.into();
    let fh = focus_handle(el_id.clone(), window, cx);
    let handler = std::rc::Rc::new(on_toggle);
    let key_handler = std::rc::Rc::clone(&handler);
    v_flex()
        .id(el_id)
        .min_w(px(MIN_POINTER_TARGET_PX))
        .min_h(px(MIN_POINTER_TARGET_PX))
        .py_0p5()
        .when(compact, |el| el.px_1())
        .when(!compact, |el| el.px_1p5())
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .cursor_pointer()
        .track_focus(&fh)
        .tab_stop(true)
        .when(selected, |el| el.bg(color.opacity(0.14)))
        .hover(|s| s.bg(tokens.row_hover))
        .focus_visible(|s| s.border_color(tokens.ring))
        .opacity(if dimmed { 0.45 } else { 1.0 })
        .child(
            h_flex()
                .items_center()
                .justify_center()
                .when(compact, |el| el.gap_0p5())
                .when(!compact, |el| el.gap_1())
                .child(div().size(px(5.5)).flex_none().rounded_full().bg(color))
                .child(
                    div()
                        .text_xs()
                        .font_family(Tokens::mono_font())
                        .text_color(if selected { tokens.fg } else { tokens.muted })
                        .whitespace_nowrap()
                        .child(label.into()),
                ),
        )
        .child(
            div()
                .text_size(rems(0.5625))
                .line_height(rems(0.6875))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if selected {
                    tokens.muted
                } else {
                    tokens.muted.opacity(0.72)
                })
                .whitespace_nowrap()
                .child(caption.into()),
        )
        .on_click(move |_, window, cx| handler(window, cx))
        .on_key_down(move |ev, window, cx| {
            if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                key_handler(window, cx);
            }
        })
}

/// Semantic tone pairing an accent fill with WCAG AA-compliant ink and badge colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticTone {
    Info,
    Success,
    Warning,
    Danger,
}

impl SemanticTone {
    /// Accent color for leading dots, borders, and 14% tint backgrounds.
    pub fn accent(self, tokens: Tokens) -> Hsla {
        match self {
            Self::Info => tokens.primary,
            Self::Success => tokens.success,
            Self::Warning => tokens.warning,
            Self::Danger => tokens.danger,
        }
    }

    /// High-contrast foreground ink for text rendered over a 14% accent tint.
    pub fn ink(self, tokens: Tokens) -> Hsla {
        match self {
            Self::Info => tokens.active_text,
            Self::Success => tokens.success_text,
            Self::Warning => tokens.warning_text,
            Self::Danger => tokens.danger_text,
        }
    }

    /// Solid badge `(background, foreground)` pair meeting WCAG AA >= 4.5:1.
    pub fn badge_colors(self, tokens: Tokens) -> (Hsla, Hsla) {
        let on_accent = if tokens.dark { tokens.canvas } else { gpui_kit::white() };
        match self {
            Self::Info => (tokens.primary, on_accent),
            Self::Success => (tokens.success, on_accent),
            Self::Warning => (tokens.badge_warning, tokens.on_warning),
            Self::Danger => (tokens.badge_danger, tokens.on_danger),
        }
    }
}

/// Compact status pill with a leading dot (e.g. Live / Paused badge in Logs).
pub fn status_pill(tone: SemanticTone, label: SharedString, tokens: Tokens) -> Div {
    let dot_color = tone.accent(tokens);
    h_flex()
        .h(rems(STATUS_PILL_HEIGHT_PX / crate::scale::BASE_REM_PX))
        .min_h(px(MIN_POINTER_TARGET_PX))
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
                .text_color(tone.ink(tokens))
                .child(label),
        )
}

/// Solid numeric count badge (e.g. sidebar refusal or error counts), clamped at `99+`.
pub fn count_badge(count: usize, tone: SemanticTone, tokens: Tokens) -> Div {
    let label = if count > 99 {
        SharedString::from("99+")
    } else {
        SharedString::from(count.to_string())
    };
    let (bg, fg) = tone.badge_colors(tokens);
    div()
        .min_w(rems(1.125))
        .h(rems(1.125))
        .px_1p5()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(bg)
        .text_xs()
        .line_height(rems(0.75))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg)
        .child(label)
}

/// Monospace severity tag rendered on a 14% semantic tint (e.g. `INFO`, `WARN`, `ERR` in Logs).
pub fn severity_tag(label: impl Into<SharedString>, tone: SemanticTone, tokens: Tokens) -> Div {
    div()
        .px_1p5()
        .py_0p5()
        .rounded(px(4.))
        .bg(tone.accent(tokens).opacity(0.14))
        .text_xs()
        .font_family(Tokens::mono_font())
        .font_weight(FontWeight::MEDIUM)
        .text_color(tone.ink(tokens))
        .flex_none()
        .child(label.into())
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
        .border_color(if tokens.dark {
            tokens.border_strong
        } else {
            tokens.border
        })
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

/// Square rounded icon tile used across activity items and empty states.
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

/// Clean borderless settings row (no heavy 32px icon box) for calm, scannable settings & accordions.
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
                .child(Icon::new(icon).small().flex_none().text_color(tokens.icon))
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

/// A settings row whose icon carries a semantic state tint (warning, danger, primary).
pub fn tinted_row(icon: IconName, tint: Hsla, title: SharedString, detail: Option<AnyElement>, _tokens: Tokens) -> Div {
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
                .child(Icon::new(icon).small().flex_none().text_color(tint))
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

/// Inner 1 px hairline divider aligned with clean row text (`16px` pad + `16px` icon + `12px` gap = `44px`).
pub fn divider(tokens: Tokens) -> Div {
    div().h(px(1.)).ml(px(DIVIDER_INSET_PX)).bg(tokens.border_subtle)
}

/// Inner 1 px hairline divider with custom left inset.
pub fn divider_inset(tokens: Tokens, inset: f32) -> Div {
    div().h(px(1.)).ml(px(inset)).bg(tokens.border_subtle)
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

#[cfg(test)]
mod tests {
    use super::{
        segment_pill_geometry, segment_width_for_label, MIN_POINTER_TARGET_PX, SEGMENT_GAP, SEGMENT_MAX_W,
        SEGMENT_MIN_W,
    };

    #[test]
    fn min_pointer_target_meets_wcag_aa() {
        const {
            assert!(
                MIN_POINTER_TARGET_PX >= 24.0,
                "WCAG 2.2 SC 2.5.8 requires interactive pointer targets of at least 24×24px"
            );
        }
    }

    #[test]
    fn segment_widths_adapt_to_en_and_fr_labels_with_counts() {
        let en_zero: Vec<f32> = ["All", "Alerts", "Errors"]
            .into_iter()
            .map(segment_width_for_label)
            .collect();
        assert_eq!(en_zero[0], SEGMENT_MIN_W);
        assert!(en_zero[1] > en_zero[0]);
        assert!((en_zero[1] - en_zero[2]).abs() < f32::EPSILON);

        let fr_zero: Vec<f32> = ["Tout", "Alertes", "Erreurs"]
            .into_iter()
            .map(segment_width_for_label)
            .collect();
        assert!(fr_zero[0] < fr_zero[1]);
        assert!((fr_zero[1] - fr_zero[2]).abs() < f32::EPSILON);

        // 3-digit French counts (13 chars) exceed the old 118px clamp so they no longer clip,
        // while keeping the total 3-segment track narrower than the old 366px equal-width track.
        let fr_three: Vec<f32> = ["Tout", "Alertes (123)", "Erreurs (123)"]
            .into_iter()
            .map(segment_width_for_label)
            .collect();
        assert!(fr_three[0] < 60.0);
        assert!(fr_three[1] > 118.0 && fr_three[1] <= SEGMENT_MAX_W);
        assert!(fr_three[2] > 118.0 && fr_three[2] <= SEGMENT_MAX_W);
        let track_w = fr_three.iter().sum::<f32>() + 2.0 * SEGMENT_GAP + 6.0 + 2.0;
        assert!(
            track_w < 366.0,
            "adaptive French 3-segment track ({track_w}px) should be narrower than legacy 366px"
        );

        // 5-digit English and French counts fit under the per-segment max cap; extreme labels clamp cleanly.
        let en_five: Vec<f32> = ["All", "Alerts (12345)", "Errors (12345)"]
            .into_iter()
            .map(segment_width_for_label)
            .collect();
        assert!(en_five[1] > 118.0 && en_five[1] <= SEGMENT_MAX_W);

        let fr_five: Vec<f32> = ["Tout", "Alertes (12345)", "Erreurs (12345)"]
            .into_iter()
            .map(segment_width_for_label)
            .collect();
        assert!(fr_five[1] > en_five[1] && fr_five[1] <= SEGMENT_MAX_W);

        assert_eq!(segment_width_for_label("Alertes (123456789)"), SEGMENT_MAX_W);
    }

    #[test]
    fn segment_pill_geometry_accumulates_preceding_widths_and_gaps() {
        let widths: Vec<f32> = ["Tout", "Alertes (123)", "Erreurs (12345)"]
            .into_iter()
            .map(segment_width_for_label)
            .collect();

        let (x0, w0) = segment_pill_geometry(&widths, 0, SEGMENT_GAP);
        assert_eq!(x0, 0.0);
        assert_eq!(w0, widths[0]);

        let (x1, w1) = segment_pill_geometry(&widths, 1, SEGMENT_GAP);
        assert!((x1 - (widths[0] + SEGMENT_GAP)).abs() < 1e-4);
        assert_eq!(w1, widths[1]);

        let (x2, w2) = segment_pill_geometry(&widths, 2, SEGMENT_GAP);
        assert!((x2 - (widths[0] + widths[1] + 2.0 * SEGMENT_GAP)).abs() < 1e-4);
        assert_eq!(w2, widths[2]);

        // Out-of-bounds clamps to the last segment; empty slice returns (0, 0).
        assert_eq!(segment_pill_geometry(&widths, 99, SEGMENT_GAP), (x2, w2));
        assert_eq!(segment_pill_geometry(&[], 0, SEGMENT_GAP), (0.0, 0.0));
    }
}
