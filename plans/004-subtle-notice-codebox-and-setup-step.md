# 004 — Subtle motion for notice banners, device-code reveal, and Setup Step 2 arrival

- **Status**: DONE
- **Commit**: 276134b
- **Severity**: LOW
- **Category**: Missed opportunities / Accessibility
- **Estimated scope**: 1 file (`crates/bd-app/src/view.rs`), small-medium

## Problem

Three low-frequency, high-attention UI transitions currently teleport without visual guidance:

1. **5-second confirmation notices** (`crates/bd-app/src/view.rs:2469-2486` on `Activity`, `crates/bd-app/src/view.rs:2819-2836` on `About`): `"Path copied."`, `"Diagnostics copied."`, and `"Sharing link copied."` pop in and vanish after 5 seconds, snapping the whole card stack up and down abruptly.
2. **Device-code box arrival** (`crates/bd-app/src/view.rs:770-772` in Setup Step 1, `crates/bd-app/src/view.rs:1414-1416` on `Sync`): When Microsoft returns the device code asynchronously, `code_box` teleports open inside the card.
3. **First-run Setup Step 1 → Step 2 transition** (`crates/bd-app/src/view.rs:743-966`): Completing Microsoft sign-in replaces the Step 1 card with Step 2 instantaneously with zero visual punctuation for this once-per-install milestone.

Current code:

```rust
// crates/bd-app/src/view.rs:2469-2486 — current (duplicated in page_about:2819-2836)
        if let Some(notice) = notice {
            sections.push(
                h_flex()
                    .px_1()
                    .gap_1p5()
                    .text_sm()
                    .text_color(if notice.failed { palette.danger } else { palette.success })
                    .child(Icon::new(...).small())
                    .child(notice.text)
                    .into_any_element(),
            );
        }
```

```rust
// crates/bd-app/src/view.rs:770-772 — current (same pattern at 1414-1416)
                        .when_some(login_code, |card, code| {
                            card.child(div().px_4().pb_4().child(self.code_box(code, palette, cx)))
                        }),
```

## Target

1. **Shared `notice_banner` helper (deduplicating `Activity` and `About`):**
   - Preserve the last displayed `Status` on `MainView` (`last_notice: Option<Status>`) so exit animation can still render the text while fading out over `180ms`.
   - Drive height with `Presence::new(id, notice.is_some()).transition(motion::spatial(motion::DURATION_NORMAL))` (`180ms`, `cubic-bezier(0.23, 1, 0.32, 1)`, snaps height under reduced motion).
   - Drive opacity with `transition((id, "fade"), if notice.is_some() { 1.0 } else { 0.0 }, motion::fade(motion::DURATION_FADE), window, cx)` (`150ms`, `ReducedMotion::Continue`, keeping a gentle opacity fade even when OS Reduce Motion is ON — per Emil Kowalski's reduced-motion principle: *"keep opacity/color, drop movement"*).
2. **Device-code box reveal:**
   - Cache `last_login_code: Option<SharedString>` on `MainView` so dismissing/cancelling `code_box` can also exit cleanly.
   - Drive with `Presence::new("login-code-presence", login_code.is_some()).transition(motion::spatial(motion::DURATION_REVEAL))` (`200ms`, `cubic-bezier(0.23, 1, 0.32, 1)`) wrapped in `MotionReveal` + opacity.
   - Under `cx.reduce_motion()`, skip height slide (`MotionReveal` snaps to `1.0`) and use a `150ms` opacity fade via `motion::fade(motion::DURATION_FADE)`.
3. **Setup Step 2 arrival (rare once-per-install moment):**
   - When `signed_in` flips `false -> true` inside `render_setup`, drive a single subtle entrance on the Step 2 container:
     - Normal motion: `180ms` `ease-out` opacity `0.0 -> 1.0` + subtle vertical settle `mt(px(6.0 * (1.0 - progress)))` (6px — subtle, never bouncy).
     - Reduced motion: `150ms` opacity-only fade `0.0 -> 1.0` (`mt(px(0.))`, zero vertical shift).

```rust
// target pattern for Setup Step 2 entrance (using gpui_kit::base::transition)
let step_opacity = gpui_kit::base::transition(
    "setup-step-2-opacity",
    if signed_in { 1.0_f32 } else { 0.0_f32 },
    crate::motion::fade(crate::motion::DURATION_FADE),
    window,
    cx,
);
let step_settle = gpui_kit::base::transition(
    "setup-step-2-settle",
    if signed_in { 0.0_f32 } else { 6.0_f32 },
    crate::motion::spatial(crate::motion::DURATION_NORMAL),
    window,
    cx,
);
// Apply `.opacity(step_opacity).mt(px(step_settle))` to the Step 2 v_flex container.
```

## Repo conventions to follow

- Depends on Plan `001` (`crate::motion::{DURATION_FADE, DURATION_NORMAL, DURATION_REVEAL, fade, spatial}`) and Plan `003` (`window: &mut Window` threaded into `page_sync`, `page_activity`, `page_about`, `render_setup`).
- Keep `MainView::render` free of entity mutations (`last_notice` / `last_login_code` are plain view-local cache fields, or updated inside the existing `cx.observe_in(&state, ...)` / `cx.observe_in(&app, ...)` observers so `render` stays clean).

## Steps

1. Thread `window: &mut Window` from `MainView::render` into `render_setup`, `page_activity`, and `page_about` (in addition to `page_sync` and `page_account` from Plan `003`).
2. Add `last_notice_activity: Option<Status>`, `last_notice_about: Option<Status>`, and `last_login_code: Option<SharedString>` to `MainView`, updated inside the `state` / `app` observers whenever `notice` or `login_code` is `Some(...)`.
3. Extract a shared `render_notice(&self, id: &'static str, active: Option<Status>, fallback: Option<Status>, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement>` helper using `Presence` + `MotionReveal` + `fade` transition, and use it in both `page_activity` and `page_about`.
4. Wrap `self.code_box(...)` in `render_setup` (`view.rs:770`) and `page_sync` (`view.rs:1414`) with `Presence` (`DURATION_REVEAL`, `200ms`) + `MotionReveal` + `fade` transition (`DURATION_FADE`, `150ms`).
5. Apply the `step_opacity` (`fade`, `150ms`) + `step_settle` (`spatial`, `180ms`, `6px -> 0px`) transition to the Step 2 `v_flex` container in `render_setup`.

## Boundaries

- Do NOT animate `Page::Sync..About` navigation swaps or `status_line` text updates (those update every 400ms during sync reads and must stay calm and instant).
- Do NOT use `scale(0)` or bouncy springs anywhere.
- Do NOT change the 5-second auto-dismiss timer in `crates/bd-app/src/state.rs`.
- Do NOT add new dependencies.

## Verification

- **Mechanical**:
  ```sh
  cargo test --offline -p bd-app
  cargo clippy --offline -p bd-app --lib -- -D warnings
  cargo clippy --offline -p bd-app --features mac-host --lib -- -D warnings
  ```
- **Feel check**:
  1. On `About`, click `Copy diagnostics` and watch the green `"Diagnostics copied."` banner appear and auto-dismiss after 5 seconds: confirm smooth reveal on enter and smooth collapse + fade on exit with no abrupt jump. Click `Copy path` while `"Diagnostics copied."` is fading out to verify interruptibility.
  2. Trigger sign-in (`BD_SETUP=signin cargo run -p bd-app -- --demo` or real account): confirm `code_box` reveals smoothly (`200ms` ease-out) and cancels cleanly without snapping.
  3. Toggle OS Reduce Motion ON and repeat steps 1–2: confirm vertical height/offset motion is completely removed while the gentle `150ms` opacity fade remains.
- **Done when**: Notice banners, device-code box, and Setup Step 2 animate smoothly under normal motion and gracefully degrade to opacity-only (`150ms`) under OS Reduce Motion.
