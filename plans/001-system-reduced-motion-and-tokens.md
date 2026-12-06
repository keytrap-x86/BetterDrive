# 001 — Sync OS reduced-motion live and centralize motion tokens

- **Status**: DONE
- **Commit**: 276134b
- **Severity**: HIGH
- **Category**: Accessibility / Cohesion & tokens
- **Estimated scope**: 4 files (`crates/bd-app/src/motion.rs` new, `crates/bd-app/src/lib.rs`, `crates/bd-app/src/view.rs`, `mac/App/Host.swift` optional live observer), small

## Problem

1. **Stale OS reduced-motion on macOS and Windows.** `gpui_kit::init(cx)` reads the operating system's reduced-motion setting once at startup (`gpui_base::reduce_motion::init`). On Linux, `gpui_base` listens to the XDG desktop portal live over D-Bus, but on macOS (`NSWorkspace.accessibilityDisplayShouldReduceMotion`) and Windows (`SPI_GETCLIENTAREAANIMATION`), `gpui_base`'s `platform::follow` is a no-op. Because BetterDrive runs persistently in the menu bar / tray (`quit_on_close() == false`), toggling macOS *Accessibility → Display → Reduce motion* or Windows *Accessibility → Visual effects → Animation effects* while BetterDrive is running is silently ignored until the user quits and relaunches the app.
2. **No app-owned motion tokens & sluggish `ease-in` exit curve.** `gpui-component`'s default `MotionTokens` defines `easing_exit` as `cubic-bezier(0.4, 0.0, 1.0, 1.0)` (pure `ease-in`, which delays visual response when closing disclosures or notices), and BetterDrive has no shared motion constants.

Current code:

```rust
// crates/bd-app/src/lib.rs:256-264 — current
fn show_window(cx: &mut App) {
    let shell = cx.global::<Shell>();
    let accounts = shell.accounts.clone();
    if let Some(window) = shell.window {
        if window.update(cx, |_, window, _| window.activate_window()).is_ok() {
            cx.activate(true);
            return;
        }
    }
```

```rust
// crates/bd-app/src/view.rs:399-403 — current
        // Follow the system when it switches between light and dark.
        subscriptions.push(cx.observe_window_appearance(window, |this, window, cx| {
            let appearance = this.app.read(cx).settings.appearance;
            crate::apply_appearance(appearance, Some(window), cx);
        }));
```

## Target

1. Re-sync OS reduced motion via `gpui_kit::base::apply_system_reduce_motion(cx)` whenever:
   - `show_window(cx)` opens or re-activates the window;
   - `observe_window_appearance` fires;
   - `observe_window_activation` fires (user switches back from System Settings / Windows Settings).
2. Add `crates/bd-app/src/motion.rs` exporting BetterDrive's shared motion tokens:
   - `DURATION_FAST`: `150ms` (micro opacity fades and reduced-motion crossfades)
   - `DURATION_NORMAL`: `180ms` (disclosures, toast/notice reveal, setup step arrival)
   - `DURATION_REVEAL`: `200ms` (device-code box arrival)
   - `ease_out()`: `Easing::CubicBezier { x1: 0.23, y1: 1.0, x2: 0.32, y2: 1.0 }` (strong ease-out for UI enter & exit)
   - `ease_in_out()`: `Easing::CubicBezier { x1: 0.77, y1: 0.0, x2: 0.175, y2: 1.0 }` (strong ease-in-out for on-screen movement)
   - `reveal_transition(duration)`: `Transition::new(duration).easing(ease_out()).reduced_motion(ReducedMotion::Finish)` (drops spatial movement under reduced motion)
   - `fade_transition(duration)`: `Transition::new(duration).easing(ease_out()).reduced_motion(ReducedMotion::Continue)` (preserves gentle opacity feedback under reduced motion)

```rust
// crates/bd-app/src/motion.rs — target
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
```

## Repo conventions to follow

- Module registration lives at the top of `crates/bd-app/src/lib.rs` in alphabetical order (`mod accounts;`, `mod host;`, `mod i18n;`, `mod motion;`, ...).
- Always import GPUI APIs through `gpui_kit::*` and `gpui_kit::base::*` (never depend on `gpui` or `gpui-base` directly in `Cargo.toml`).
- Exemplar of window observation in `crates/bd-app/src/view.rs:400-403`:
  ```rust
  subscriptions.push(cx.observe_window_appearance(window, |this, window, cx| {
      let appearance = this.app.read(cx).settings.appearance;
      crate::apply_appearance(appearance, Some(window), cx);
  }));
  ```

## Steps

1. Create `crates/bd-app/src/motion.rs` with the exact token definitions shown in **Target** above, plus a unit test verifying all durations stay `< 300ms` and `ease_out()` / `ease_in_out()` match the exact control points.
2. Register `pub(crate) mod motion;` in `crates/bd-app/src/lib.rs` (alphabetically between `mac` and `onedrive_linux`).
3. In `crates/bd-app/src/lib.rs:show_window`, call `gpui_kit::base::apply_system_reduce_motion(cx);` at the very start of `show_window` before activating an existing window or opening a new one.
4. In `crates/bd-app/src/view.rs:MainView::new`, right after `observe_window_appearance`:
   - Add `gpui_kit::base::apply_system_reduce_motion(cx);` inside the `observe_window_appearance` callback.
   - Add an activation observer so returning from System Settings / Windows Settings immediately updates `cx.reduce_motion()`:
     ```rust
     subscriptions.push(cx.observe_window_activation(window, |_, window, cx| {
         if window.is_window_active() {
             gpui_kit::base::apply_system_reduce_motion(cx);
             cx.notify();
         }
     }));
     ```

## Boundaries

- Do NOT modify `Cargo.toml` or add new dependencies.
- Do NOT override `gpui_kit::base::set_reduce_motion_preference` to `Allow` or `Reduce`; keep `ReduceMotionPreference::System` as the source of truth.
- Do NOT animate page switches (`Page::Sync..About`), account switches, or keyboard shortcuts.
- If `cx.observe_window_activation` signature differs from the commit stamp, STOP and check `gpui-pre-0.3.15` instead of guessing.

## Verification

- **Mechanical**:
  ```sh
  cargo test --offline -p bd-app
  cargo clippy --offline -p bd-app --lib -- -D warnings
  cargo clippy --offline -p bd-app --features mac-host --lib -- -D warnings
  ```
  All pass with 0 warnings and the new `motion` unit test passing.
- **Feel check**:
  1. Launch `cargo run -p bd-app -- --demo`.
  2. Toggle macOS *System Settings → Accessibility → Display → Reduce motion* (or Windows *Settings → Accessibility → Visual effects → Animation effects*) while BetterDrive stays running.
  3. Switch back to BetterDrive and toggle a `Switch` (e.g., Bandwidth limits) or `Progress` bar: with Reduce Motion ON, the switch thumb jumps immediately without spring travel; toggle Reduce Motion OFF, switch back to BetterDrive, and confirm the spring resumes immediately without restarting the app.
- **Done when**: OS reduced-motion changes take effect immediately on window focus/reopen on macOS and Windows (in addition to live D-Bus updates on Linux), and `crates/bd-app/src/motion.rs` provides the shared tokens for plans `003` and `004`.
