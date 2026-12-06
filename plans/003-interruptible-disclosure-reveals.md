# 003 — Interruptible height reveals for Transfer rules and Choose folders

- **Status**: DONE
- **Commit**: 276134b
- **Severity**: MEDIUM
- **Category**: Missed opportunities / Interruptibility
- **Estimated scope**: 1 file (`crates/bd-app/src/view.rs`), medium

## Problem

Three occasional inline disclosure panels — **Excluded files** (`editing_exclusions`), **Bandwidth limits** (`editing_limits`), and **Choose folders** (`choosing_folders`) — mount and unmount abruptly with plain `if` blocks. Clicking `Edit`/`Done` or `Choose folders`/`Done` teleports the card height and snaps every section below it instantaneously with no spatial continuity.

Current code:

```rust
// crates/bd-app/src/view.rs:1895-1919 — current
        if editing_exclusions {
            let can_add_exclusion = ...;
            rules = rules
                .child(h_flex().pl(px(58.)).pr_4().pb_3().gap_2()...)
                .when(!prefs.exclude.is_empty(), |card| card.child(chips));
        }
```

```rust
// crates/bd-app/src/view.rs:1941-1958 — current
        if editing_limits {
            rules = rules
                .child(limit_row("limit-download", ...))
                .child(limit_row("limit-upload", ...))
                .pb_2();
        }
```

```rust
// crates/bd-app/src/view.rs:2671-2730 — current
        if choosing {
            folders = folders.child(divider(palette).ml_0());
            folders = match &state.top_folders { ... };
        }
```

## Target

Wrap all three disclosure bodies in `gpui_kit::base::MotionReveal` driven by `gpui_kit::base::Presence` using `crate::motion::spatial(crate::motion::DURATION_NORMAL)` (`180ms`, `cubic-bezier(0.23, 1.0, 0.32, 1.0)`, `ReducedMotion::Finish`):

- Mid-flight clicks on `Edit`/`Done` or `Choose folders`/`Done` reverse smoothly from the current height (never restart from zero — `Presence` tracks current sampled progress and scales reversal duration proportionally).
- When `PresenceSample::should_render()` is `false` (`PresencePhase::Absent`), the body is completely unmounted (zero idle layout or paint cost).
- Content inside `MotionReveal` also fades gently (`opacity(sample.progress)`), so text doesn't look starkly clipped while sliding open/closed.
- When `cx.reduce_motion()` is `true`, `Presence` snaps directly to `Present`/`Absent` on the first frame with zero spatial animation frames.

```rust
// target helper in crates/bd-app/src/view.rs
fn animated_disclosure(
    id: &'static str,
    open: bool,
    window: &mut Window,
    cx: &mut Context<MainView>,
    content: impl FnOnce(&mut Context<MainView>) -> AnyElement,
) -> Option<AnyElement> {
    let sample = gpui_kit::base::Presence::new(id, open)
        .transition(crate::motion::spatial(crate::motion::DURATION_NORMAL))
        .sample(window, cx);
    sample.should_render().then(|| {
        let child = div().opacity(sample.progress).child(content(cx)).into_any_element();
        gpui_kit::base::MotionReveal::new((id, "reveal"), sample.progress, child).into_any_element()
    })
}
```

## Repo conventions to follow

- Depends on Plan `001` (`crate::motion::{DURATION_NORMAL, spatial}`).
- `page_sync` and `page_account` currently receive `(palette: Palette, cx: &mut Context<Self>)`; thread `window: &mut Window` from `MainView::render` (`render` already receives `window: &mut Window`, currently named `_window`).
- Keep element IDs stable and distinct per disclosure (`"disclosure-exclusions"`, `"disclosure-limits"`, `"disclosure-folders"`) so `Presence` preserves state across re-renders.

## Steps

1. Update `MainView::render` (`crates/bd-app/src/view.rs:2977`) to rename `_window` to `window` and pass `window` to `self.page_sync(palette, window, cx)` and `self.page_account(palette, window, cx)`.
2. Add the `animated_disclosure` helper in `crates/bd-app/src/view.rs`.
3. Replace `if editing_exclusions { ... }` (`crates/bd-app/src/view.rs:1895-1919`) with `if let Some(panel) = animated_disclosure("disclosure-exclusions", editing_exclusions, window, cx, ...) { rules = rules.child(panel); }`, wrapping the exclusion input row and optional `chips` inside a `v_flex()`.
4. Replace `if editing_limits { ... }` (`crates/bd-app/src/view.rs:1941-1958`) with `if let Some(panel) = animated_disclosure("disclosure-limits", editing_limits, window, cx, ...) { rules = rules.child(panel); }`, wrapping both `limit_row`s inside a `v_flex().pb_2()`.
5. Replace `if choosing { ... }` (`crates/bd-app/src/view.rs:2671-2730`) with `if let Some(panel) = animated_disclosure("disclosure-folders", choosing, window, cx, ...) { folders = folders.child(panel); }`, wrapping the top divider and matched `FolderList` content inside a `v_flex()`.

## Boundaries

- Do NOT animate `Page::Sync..About` tab switches, `account_switcher`, or `confirming_remove`/`confirming_download_all`/`confirming_unlink` button swaps (those inline button swaps should remain snappy and immediate).
- Do NOT change the layout, spacing, or behavior of the inputs/chips/switches/checkboxes inside the disclosures.
- Do NOT add new dependencies.

## Verification

- **Mechanical**:
  ```sh
  cargo test --offline -p bd-app
  cargo clippy --offline -p bd-app --lib -- -D warnings
  cargo clippy --offline -p bd-app --features mac-host --lib -- -D warnings
  ```
- **Feel check**:
  1. Launch `cargo run -p bd-app -- --demo`, go to `Sync`, and click `Edit` on `Excluded files` and `Bandwidth limits`: confirm each panel reveals smoothly over `180ms` with a fast start and calm settle.
  2. Rapidly click `Edit` / `Done` 5 times mid-animation: confirm the reveal reverses smoothly from its current height and never jumps or restarts from 0.
  3. Go to `Account` and toggle `Choose folders` / `Done`: confirm smooth height reveal and clean scroll inside the `260px` max-height list.
  4. Enable OS Reduce Motion (from Plan `001`) and toggle each disclosure: confirm zero spatial height animation — instant open/close.
- **Done when**: All three disclosures reveal and collapse smoothly with mid-flight interruption support, unmount cleanly when closed, and snap immediately under OS Reduce Motion.
