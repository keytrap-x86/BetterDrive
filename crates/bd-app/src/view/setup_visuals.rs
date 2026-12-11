//! Onboarding wizard visual components (icon theme picker and animated logo).

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::base::motion::transition;
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable as _};
use gpui_kit::{
    canvas, div, img, point, px, rgb, size, Bounds, BoxShadow, Context, Corners, Div, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window,
};

use crate::settings::Appearance;
use crate::theme::Tokens;
use crate::ui::{btn_primary_lg, btn_secondary_lg, focus_handle};

use super::MainView;

impl MainView {
    pub(super) fn render_icon_theme_picker(
        &mut self,
        active_idx: usize,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let slot_w: f32 = 34.0;
        let slot_h: f32 = 30.0;
        let gap: f32 = 2.0;
        let pad: f32 = 3.0;
        let stride = slot_w + gap;

        let target_x = pad + active_idx as f32 * stride;
        let active_x = transition(
            "wizard-theme-active-x",
            target_x,
            crate::motion::spatial(Duration::from_millis(220)),
            window,
            cx,
        );
        // Mid-flight liquid morph: capsule stretches horizontally while sliding and settles back.
        let travel = (target_x - active_x).abs();
        let hover_active = self.motion.wizard_theme_hover == Some(active_idx);
        let hover_swell = transition(
            "wizard-theme-active-swell",
            if hover_active { 1.0_f32 } else { 0.0_f32 },
            crate::motion::spatial(Duration::from_millis(160)),
            window,
            cx,
        );
        let stretch_x = (travel * 0.34).min(14.0) + hover_swell * 2.0;
        let squish_y = (travel * 0.07).min(2.2);
        let pill_w = slot_w + stretch_x;
        let pill_h = slot_h - squish_y;
        let pill_left = active_x - stretch_x * 0.5;
        let pill_top = pad + squish_y * 0.5;

        // Soft hover-tracking capsule that glides smoothly to any hovered inactive icon.
        let hovered_inactive = self.motion.wizard_theme_hover.filter(|&i| i != active_idx);
        let hover_target_x = pad + hovered_inactive.unwrap_or(active_idx) as f32 * stride;
        let hover_x = transition(
            "wizard-theme-hover-x",
            hover_target_x,
            crate::motion::spatial(Duration::from_millis(180)),
            window,
            cx,
        );
        let hover_opacity = transition(
            "wizard-theme-hover-op",
            if hovered_inactive.is_some() { 1.0_f32 } else { 0.0_f32 },
            crate::motion::fade(Duration::from_millis(140)),
            window,
            cx,
        );
        let hover_stretch = ((hover_target_x - hover_x).abs() * 0.25).min(10.0);

        let hover_capsule = div()
            .absolute()
            .top(px(pad + 1.0))
            .left(px(hover_x - hover_stretch * 0.5))
            .w(px(slot_w + hover_stretch))
            .h(px(slot_h - 2.0))
            .rounded_full()
            .bg(palette.hover_subtle.opacity(hover_opacity));

        let active_capsule = div()
            .absolute()
            .top(px(pill_top))
            .left(px(pill_left))
            .w(px(pill_w))
            .h(px(pill_h))
            .rounded_full()
            .bg(palette.surface)
            .border_1()
            .border_color(if palette.dark {
                gpui_kit::white().opacity(0.14)
            } else {
                palette.border
            })
            .shadow(vec![
                BoxShadow {
                    color: gpui_kit::white().opacity(if palette.dark { 0.14 } else { 0.90 }),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(1.),
                    spread_radius: px(0.),
                    inset: true,
                },
                BoxShadow {
                    color: gpui_kit::black().opacity(if palette.dark { 0.34 } else { 0.10 }),
                    offset: point(px(0.), px(1.5)),
                    blur_radius: px(4.),
                    spread_radius: px(0.),
                    inset: false,
                },
            ]);

        let items: [(usize, &'static str, IconName, Appearance, Hsla); 3] = [
            (
                0,
                "wizard-theme-sys",
                IconName::SunMoon,
                Appearance::System,
                palette.primary,
            ),
            (
                1,
                "wizard-theme-light",
                IconName::Sun,
                Appearance::Light,
                palette.apricot,
            ),
            (
                2,
                "wizard-theme-dark",
                IconName::Moon,
                Appearance::Dark,
                palette.primary,
            ),
        ];

        let mut row = h_flex().relative().gap(px(gap)).items_center();
        for (idx, id, icon, choice, active_tint) in items {
            let is_active = idx == active_idx;
            let is_hovered = self.motion.wizard_theme_hover == Some(idx);
            let fh = focus_handle(id, window, cx);
            let lift = transition(
                (id, "lift"),
                if is_hovered && !is_active { -1.2_f32 } else { 0.0_f32 },
                crate::motion::spatial(Duration::from_millis(150)),
                window,
                cx,
            );
            let icon_color = if is_active {
                active_tint
            } else if is_hovered {
                palette.fg
            } else {
                palette.muted
            };

            row = row.child(
                div()
                    .id(id)
                    .w(px(slot_w))
                    .h(px(slot_h))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .track_focus(&fh)
                    .tab_stop(true)
                    .focus_visible(|s| s.border_color(palette.ring))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        let next = if *hovered {
                            Some(idx)
                        } else if this.motion.wizard_theme_hover == Some(idx) {
                            None
                        } else {
                            this.motion.wizard_theme_hover
                        };
                        if next != this.motion.wizard_theme_hover {
                            this.motion.wizard_theme_hover = next;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.app.update(cx, |s, cx| s.set_appearance(choice, cx));
                        crate::apply_appearance(choice, Some(window), cx);
                    }))
                    .on_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, window, cx| {
                        if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                            this.app.update(cx, |s, cx| s.set_appearance(choice, cx));
                            crate::apply_appearance(choice, Some(window), cx);
                        }
                    }))
                    .child(div().mt(px(lift)).child(Icon::new(icon).small().text_color(icon_color))),
            );
        }

        div()
            .id("wizard-theme-picker")
            .relative()
            .p(px(pad))
            .rounded_full()
            .bg(palette.segment_track)
            .border_1()
            .border_color(palette.border_subtle)
            .shadow(vec![BoxShadow {
                color: gpui_kit::black().opacity(if palette.dark { 0.28 } else { 0.06 }),
                offset: point(px(0.), px(1.)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: true,
            }])
            .child(hover_capsule)
            .child(active_capsule)
            .child(row)
    }
}

/// Smoothly samples the BetterDrive cloud icon's 3-color palette
/// (Electric Indigo -> Orchid Pink -> Warm Apricot) along a cyclic phase `u` in `[0, 1)`.
fn icon_palette_color(u: f32) -> Hsla {
    let c0: Hsla = rgb(0x6366FF).into(); // Left cloud lobe — Indigo
    let c1: Hsla = rgb(0xF35AC4).into(); // Top cloud lobe — Orchid Pink
    let c2: Hsla = rgb(0xFFA048).into(); // Right cloud lobe — Warm Apricot
    let stops = [c0, c1, c2];
    let p = u.rem_euclid(1.0) * 3.0;
    let idx = (p.floor() as usize) % 3;
    let next = (idx + 1) % 3;
    let f = p - p.floor();
    let a = stops[idx];
    let b = stops[next];
    // Shortest-arc hue interpolation so Indigo <-> Orchid <-> Apricot never passes through green.
    let mut dh = b.h - a.h;
    if dh > 0.5 {
        dh -= 1.0;
    } else if dh < -0.5 {
        dh += 1.0;
    }
    Hsla {
        h: (a.h + dh * f).rem_euclid(1.0),
        s: a.s + (b.s - a.s) * f,
        l: a.l + (b.l - a.l) * f,
        a: 1.0,
    }
}

/// Maps an angle (radians, screen coords: 0=right, -PI/2=top, PI=left) to the
/// BetterDrive cloud icon's natural 3-color spatial palette:
/// Left = Electric Indigo, Top = Orchid Pink, Right = Warm Apricot.
fn icon_angle_color(ang: f32, color_shift: f32) -> Hsla {
    // Map angle so PI -> 0.0 (Indigo), -PI/2 -> 1/3 (Orchid), ~0.15 -> 2/3 (Apricot).
    let normalized = ((ang + std::f32::consts::PI) / (2.0 * std::f32::consts::PI) + color_shift).rem_euclid(1.0);
    icon_palette_color(normalized)
}

/// Duration of the Welcome logo solar-corona entrance shimmer before settling to rest.
const LOGO_CORONA_SETTLE_DURATION: Duration = Duration::from_millis(1200);

#[derive(Debug, Clone, Copy, PartialEq)]
struct CoronaMotionState {
    /// Elapsed animation time in seconds (`0.0` when static or settled).
    elapsed_secs: f32,
    /// Smoothly decaying motion envelope in `[0.0, 1.0]` (`0.0` when static or settled).
    envelope: f32,
    /// Whether the paint pass should schedule another animation frame.
    request_next_frame: bool,
}

/// Computes bounded solar-corona motion state for the Welcome logo.
///
/// Plays a brief entrance shimmer over [`LOGO_CORONA_SETTLE_DURATION`], eases smoothly
/// to `0.0` at the settle boundary, and stops requesting frames once settled (0% idle
/// CPU/GPU). Under OS Reduce Motion, returns the static resting pose immediately.
fn corona_motion_state(elapsed: Duration, reduce_motion: bool, window_active: bool) -> CoronaMotionState {
    if reduce_motion {
        return CoronaMotionState {
            elapsed_secs: 0.0,
            envelope: 0.0,
            request_next_frame: false,
        };
    }

    let settle_secs = LOGO_CORONA_SETTLE_DURATION.as_secs_f32();
    let elapsed_secs = elapsed.as_secs_f32();
    let progress = (elapsed_secs / settle_secs).clamp(0.0, 1.0);
    if progress >= 1.0 {
        return CoronaMotionState {
            elapsed_secs: 0.0,
            envelope: 0.0,
            request_next_frame: false,
        };
    }

    let remaining = 1.0 - progress;
    let envelope = remaining * remaining * (3.0 - 2.0 * remaining);
    CoronaMotionState {
        elapsed_secs,
        envelope,
        request_next_frame: window_active,
    }
}

/// Renders the BetterDrive app icon surrounded by an organic, wavy solar-corona
/// glow whose individual rays vary in length, thickness, and sway speed — colored
/// from the icon's Indigo / Orchid Pink / Warm Apricot palette.
pub(super) fn render_shiny_logo(
    side: f32,
    palette: Tokens,
    started_at: Instant,
    reduce_motion: bool,
) -> impl IntoElement {
    let stage: f32 = side + 200.0;
    let pad = (stage - side) * 0.5;
    let radius = side * 0.224;

    let indigo: Hsla = rgb(0x6366FF).into();
    let orchid: Hsla = rgb(0xF35AC4).into();
    let apricot: Hsla = rgb(0xFFA048).into();

    // GPU-native solar corona evaluated directly in the paint pass over a finite
    // settle window (eases to rest with 0% idle GPU/CPU draw; static under Reduce Motion).
    let glow_canvas = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let motion = corona_motion_state(started_at.elapsed(), reduce_motion, window.is_window_active());
            if motion.request_next_frame {
                window.request_animation_frame();
            }
            let t = motion.elapsed_secs;
            let envelope = motion.envelope;

            let cx = f32::from(bounds.origin.x) + f32::from(bounds.size.width) * 0.5;
            let cy = f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5;
            let dark = palette.dark;
            let color_shift = (t * 0.055) * envelope;
            let rim_color = icon_palette_color(0.15 + (t * 0.08) * envelope);

            // 1. Steady soft tri-color core glow hugging the icon squircle.
            let core_lobes: [(f32, Hsla, f32); 3] = [
                (std::f32::consts::PI, indigo, if dark { 0.36 } else { 0.25 }),
                (-std::f32::consts::FRAC_PI_2, orchid, if dark { 0.32 } else { 0.22 }),
                (0.15, apricot, if dark { 0.32 } else { 0.22 }),
            ];
            for (ang, color, alpha) in core_lobes {
                let off = side * 0.10;
                let sz = side * 0.80;
                let b = Bounds::new(
                    point(px(cx + ang.cos() * off - sz * 0.5), px(cy + ang.sin() * off - sz * 0.5)),
                    size(px(sz), px(sz)),
                );
                window.paint_drop_shadows(
                    b,
                    Corners::all(px(sz * 0.30)),
                    &[BoxShadow {
                        color: color.opacity(alpha),
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(18.),
                        spread_radius: px(0.),
                        inset: false,
                    }],
                );
            }

            // 2. 12 distinct, softly blurred wavy solar corona rays ("rayons") with uneven
            //    lengths, thicknesses, and lively independent undulation (no hard vector edges).
            //    Tuple: (angle_deg, base_length_factor, base_thickness_px, wave_freq, phase)
            const RAYS: [(f32, f32, f32, f32, f32); 12] = [
                (10.0, 1.50, 11.5, 1.65, 0.2),
                (42.0, 0.78, 6.0, 2.25, 1.8),
                (70.0, 1.66, 13.5, 1.40, 3.2),
                (102.0, 0.84, 6.8, 2.10, 0.9),
                (132.0, 1.48, 11.0, 1.55, 4.5),
                (165.0, 0.74, 5.8, 2.35, 2.4),
                (194.0, 1.68, 14.0, 1.35, 5.1),
                (226.0, 0.86, 6.6, 2.05, 1.2),
                (255.0, 1.54, 12.0, 1.50, 3.9),
                (288.0, 0.78, 6.0, 2.30, 0.6),
                (316.0, 1.62, 13.0, 1.45, 2.8),
                (344.0, 0.82, 6.5, 2.15, 4.9),
            ];

            let half = side * 0.5;
            let corona_spin = (t * 0.18) * envelope;
            for (deg, len_fac, base_w, freq, phase) in RAYS {
                let base_ang = deg.to_radians() + corona_spin;
                let (sway, len_wave, thick_wave, shimmer) = if envelope == 0.0 {
                    (0.0, 0.0, 1.0, 1.0)
                } else {
                    let s1 = (t * freq + phase).sin();
                    let s2 = (t * (freq * 0.63) + phase * 1.7).cos();
                    let raw_thick_wave = 0.82 + 0.26 * (t * (freq * 0.85) + phase * 0.9).cos();
                    let raw_shimmer = 0.68 + 0.44 * (0.5 + 0.5 * s1);
                    (
                        0.12 * (t * (freq * 0.72) + phase * 1.3).sin() * envelope,
                        (0.46 * s1 + 0.18 * s2) * envelope,
                        1.0 + (raw_thick_wave - 1.0) * envelope,
                        1.0 + (raw_shimmer - 1.0) * envelope,
                    )
                };

                let ang = base_ang + sway;
                let dx = ang.cos();
                let dy = ang.sin();

                let reach = (side * 0.46) * (len_fac + len_wave).max(0.35);
                let ray_w = base_w * thick_wave;
                let color = icon_angle_color(ang, color_shift);

                // Step 3 tapering, softly blurred SDF light plumes outward along each ray:
                // tight enough blur (8-16px) so individual sunbeams read clearly as wavy rays,
                // yet 100% Gaussian-soft with zero visible lines.
                // Tuple: (fraction_along_ray, size_factor, blur_px, dark_alpha, light_alpha)
                let steps: [(f32, f32, f32, f32, f32); 3] = [
                    (0.24, 1.30, 8.0 + ray_w * 0.35, 0.34, 0.26),
                    (0.58, 0.92, 11.0 + ray_w * 0.45, 0.26, 0.20),
                    (0.92, 0.58, 14.5 + ray_w * 0.55, 0.18, 0.13),
                ];
                for (frac, sz_fac, blur, da, la) in steps {
                    let dist = half * 0.82 + reach * frac;
                    let sz = (ray_w * sz_fac).clamp(5.0, 20.0);
                    let b = Bounds::new(
                        point(px(cx + dx * dist - sz * 0.5), px(cy + dy * dist - sz * 0.5)),
                        size(px(sz), px(sz)),
                    );
                    let alpha = (if dark { da } else { la } * shimmer).clamp(0.0, 0.52);
                    window.paint_drop_shadows(
                        b,
                        Corners::all(px(sz * 0.5)),
                        &[BoxShadow {
                            color: color.opacity(alpha),
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(blur),
                            spread_radius: px(0.),
                            inset: false,
                        }],
                    );
                }
            }

            // 3. Soft luminous rim hugging the icon squircle edge.
            let icon_bounds = Bounds::new(
                point(px(cx - side * 0.5), px(cy - side * 0.5)),
                size(px(side), px(side)),
            );
            window.paint_drop_shadows(
                icon_bounds,
                Corners::all(px(radius)),
                &[BoxShadow {
                    color: rim_color.opacity(if dark { 0.44 } else { 0.26 }),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(6.),
                    spread_radius: px(0.5),
                    inset: false,
                }],
            );
        },
    )
    .size_full();

    let stage_layer = div()
        .absolute()
        .top(px(-pad))
        .left(px(-pad))
        .size(px(stage))
        .child(glow_canvas);

    // Crisp luminous icon sitting cleanly inside its wavy solar corona.
    let crisp_icon = div()
        .relative()
        .size(px(side))
        .rounded(px(radius))
        .overflow_hidden()
        .border_1()
        .border_color(if palette.dark {
            orchid.opacity(0.38)
        } else {
            indigo.opacity(0.24)
        })
        .child(img("bd/app-icon.png").size_full().rounded(px(radius)));

    div()
        .relative()
        .size(px(side))
        .flex_none()
        .child(stage_layer)
        .child(crisp_icon)
}

pub(super) fn step_intro(title: SharedString, subtitle: SharedString, palette: Tokens) -> Div {
    v_flex()
        .gap_1()
        .px_0p5()
        .child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.fg)
                .child(title),
        )
        .child(div().text_sm().text_color(palette.muted).child(subtitle))
}

pub(super) fn wizard_primary(id: &'static str, palette: Tokens) -> gpui_kit::component::button::Button {
    btn_primary_lg(id)
        .rounded(px(9.))
        .font_weight(FontWeight::SEMIBOLD)
        .border_1()
        .border_color(gpui_kit::white().opacity(if palette.dark { 0.18 } else { 0.22 }))
        .shadow(vec![
            BoxShadow {
                color: gpui_kit::white().opacity(if palette.dark { 0.34 } else { 0.38 }),
                offset: point(px(0.), px(1.)),
                blur_radius: px(1.5),
                spread_radius: px(0.),
                inset: true,
            },
            BoxShadow {
                color: gpui_kit::black().opacity(if palette.dark { 0.32 } else { 0.24 }),
                offset: point(px(0.), px(-1.5)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: true,
            },
            BoxShadow {
                color: gpui_kit::white().opacity(0.10),
                offset: point(px(0.), px(0.)),
                blur_radius: px(3.),
                spread_radius: px(0.5),
                inset: true,
            },
            BoxShadow {
                color: gpui_kit::black().opacity(if palette.dark { 0.32 } else { 0.16 }),
                offset: point(px(0.), px(1.)),
                blur_radius: px(3.),
                spread_radius: px(0.),
                inset: false,
            },
            BoxShadow {
                color: palette.primary.opacity(if palette.dark { 0.30 } else { 0.24 }),
                offset: point(px(0.), px(6.)),
                blur_radius: px(16.),
                spread_radius: px(-3.),
                inset: false,
            },
        ])
}

pub(super) fn wizard_secondary(id: &'static str, palette: Tokens) -> gpui_kit::component::button::Button {
    btn_secondary_lg(id).rounded(px(9.)).shadow(vec![
        BoxShadow {
            color: gpui_kit::white().opacity(if palette.dark { 0.11 } else { 0.85 }),
            offset: point(px(0.), px(1.)),
            blur_radius: px(1.),
            spread_radius: px(0.),
            inset: true,
        },
        BoxShadow {
            color: gpui_kit::black().opacity(if palette.dark { 0.30 } else { 0.08 }),
            offset: point(px(0.), px(-1.2)),
            blur_radius: px(1.5),
            spread_radius: px(0.),
            inset: true,
        },
        BoxShadow {
            color: gpui_kit::black().opacity(if palette.dark { 0.24 } else { 0.06 }),
            offset: point(px(0.), px(1.)),
            blur_radius: px(3.),
            spread_radius: px(0.),
            inset: false,
        },
    ])
}

pub(super) fn pill(label: SharedString, fg: Hsla, bg: Hsla) -> Div {
    div()
        .px_2()
        .py_0p5()
        .rounded(px(6.))
        .bg(bg)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .whitespace_nowrap()
        .child(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corona_motion_eases_and_stops_at_settle_boundary() {
        let start = corona_motion_state(Duration::ZERO, false, true);
        assert!(start.request_next_frame);
        assert!((start.envelope - 1.0).abs() < f32::EPSILON);
        assert!((start.elapsed_secs - 0.0).abs() < f32::EPSILON);

        let mid = corona_motion_state(LOGO_CORONA_SETTLE_DURATION / 2, false, true);
        assert!(mid.request_next_frame);
        assert!(mid.envelope > 0.0 && mid.envelope < 1.0);
        assert!((mid.envelope - 0.5).abs() < 1e-5);

        let near_end = corona_motion_state(LOGO_CORONA_SETTLE_DURATION - Duration::from_millis(10), false, true);
        assert!(near_end.request_next_frame);
        assert!(near_end.envelope > 0.0 && near_end.envelope < mid.envelope);

        let at_boundary = corona_motion_state(LOGO_CORONA_SETTLE_DURATION, false, true);
        assert!(!at_boundary.request_next_frame);
        assert_eq!(at_boundary.envelope, 0.0);
        assert_eq!(at_boundary.elapsed_secs, 0.0);

        let after_boundary = corona_motion_state(LOGO_CORONA_SETTLE_DURATION + Duration::from_secs(5), false, true);
        assert!(!after_boundary.request_next_frame);
        assert_eq!(after_boundary.envelope, 0.0);
        assert_eq!(after_boundary.elapsed_secs, 0.0);
    }

    #[test]
    fn corona_motion_is_static_under_reduce_motion() {
        for elapsed in [
            Duration::ZERO,
            Duration::from_millis(250),
            LOGO_CORONA_SETTLE_DURATION,
            Duration::from_secs(10),
        ] {
            for window_active in [true, false] {
                let state = corona_motion_state(elapsed, true, window_active);
                assert!(!state.request_next_frame);
                assert_eq!(state.envelope, 0.0);
                assert_eq!(state.elapsed_secs, 0.0);
            }
        }
    }

    #[test]
    fn corona_motion_skips_frame_requests_when_window_inactive() {
        let mid_inactive = corona_motion_state(LOGO_CORONA_SETTLE_DURATION / 2, false, false);
        assert!(!mid_inactive.request_next_frame);
        assert!(mid_inactive.envelope > 0.0 && mid_inactive.envelope < 1.0);

        let settled_inactive = corona_motion_state(LOGO_CORONA_SETTLE_DURATION, false, false);
        assert!(!settled_inactive.request_next_frame);
        assert_eq!(settled_inactive.envelope, 0.0);
        assert_eq!(settled_inactive.elapsed_secs, 0.0);
    }
}
