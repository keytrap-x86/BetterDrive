//! Shared motion tokens for BetterDrive's GPUI window.

use std::time::Duration;

use gpui_kit::base::{Easing, ReducedMotion, Transition};

/// Gentle non-spatial fade duration (also used when OS reduced motion is active).
pub const DURATION_FADE: Duration = Duration::from_millis(150);
/// Default duration for inline disclosures, notices, and step arrivals.
pub const DURATION_NORMAL: Duration = Duration::from_millis(180);
/// Slightly longer duration for larger async panels (e.g. device-code box).
pub const DURATION_REVEAL: Duration = Duration::from_millis(200);

/// Strong ease-out (`cubic-bezier(0.23, 1, 0.32, 1)`) for UI entrances and exits.
pub fn ease_out() -> Easing {
    Easing::CubicBezier {
        x1: 0.23,
        y1: 1.0,
        x2: 0.32,
        y2: 1.0,
    }
}

/// Strong ease-in-out (`cubic-bezier(0.77, 0, 0.175, 1)`) for on-screen movement.
#[allow(dead_code)]
pub fn ease_in_out() -> Easing {
    Easing::CubicBezier {
        x1: 0.77,
        y1: 0.0,
        x2: 0.175,
        y2: 1.0,
    }
}

/// Spatial transition (height reveal, offset): finishes immediately under reduced motion.
pub fn spatial(duration: Duration) -> Transition {
    Transition::new(duration)
        .easing(ease_out())
        .reduced_motion(ReducedMotion::Finish)
}

/// Non-spatial transition (opacity only): stays gentle under reduced motion.
pub fn fade(duration: Duration) -> Transition {
    Transition::new(duration)
        .easing(ease_out())
        .reduced_motion(ReducedMotion::Continue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_tokens_stay_under_300ms_and_match_curves() {
        let ceiling = Duration::from_millis(300);
        assert!(DURATION_FADE < ceiling);
        assert!(DURATION_NORMAL < ceiling);
        assert!(DURATION_REVEAL < ceiling);
        assert_eq!(DURATION_FADE, Duration::from_millis(150));
        assert_eq!(DURATION_NORMAL, Duration::from_millis(180));
        assert_eq!(DURATION_REVEAL, Duration::from_millis(200));

        match ease_out() {
            Easing::CubicBezier { x1, y1, x2, y2 } => {
                assert!((x1 - 0.23).abs() < f32::EPSILON);
                assert!((y1 - 1.0).abs() < f32::EPSILON);
                assert!((x2 - 0.32).abs() < f32::EPSILON);
                assert!((y2 - 1.0).abs() < f32::EPSILON);
            }
            other => panic!("expected CubicBezier for ease_out(), got {other:?}"),
        }

        match ease_in_out() {
            Easing::CubicBezier { x1, y1, x2, y2 } => {
                assert!((x1 - 0.77).abs() < f32::EPSILON);
                assert!((y1 - 0.0).abs() < f32::EPSILON);
                assert!((x2 - 0.175).abs() < f32::EPSILON);
                assert!((y2 - 1.0).abs() < f32::EPSILON);
            }
            other => panic!("expected CubicBezier for ease_in_out(), got {other:?}"),
        }

        let _ = spatial(DURATION_NORMAL);
        let _ = fade(DURATION_FADE);
    }
}
