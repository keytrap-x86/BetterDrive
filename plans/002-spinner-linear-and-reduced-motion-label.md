# 002 — Use linear easing on spinners and show loading text under reduced motion

- **Status**: DONE
- **Commit**: 276134b
- **Severity**: HIGH
- **Category**: Easing & duration / Accessibility
- **Estimated scope**: 3 files (`crates/bd-app/src/view.rs`, `crates/bd-app/locales/en.yml`, `crates/bd-app/locales/fr.yml`), very small

## Problem

1. **Wrong easing on constant rotation.** Both `Spinner::new()` instances in BetterDrive inherit `gpui-component`'s default `ease_in_out` (`0.8s`), causing the spinner to visibly accelerate and stall on every rotation instead of spinning at a constant speed. Constant motion must use `linear`.
2. **Silent frozen icon under Reduce Motion.** Under `cx.reduce_motion() == true`, `gpui-component`'s `Spinner` stops requesting frames and freezes statically at 0°. In `status_line_for` this is fine because descriptive text sits next to it, but in `FolderList::Loading` (`Choose folders`), the spinner renders completely alone — looking like a stuck icon when OS Reduce Motion is enabled.

Current code:

```rust
// crates/bd-app/src/view.rs:647-649 — current
            .when(state.busy, |line| {
                line.child(Spinner::new().small().color(palette.muted))
            })
```

```rust
// crates/bd-app/src/view.rs:2674-2679 — current
                FolderList::Idle | FolderList::Loading => folders.child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .child(Spinner::new().small().color(palette.muted)),
                ),
```

## Target

- Both `Spinner::new()` calls explicitly set `.ease(gpui_kit::linear)`.
- `FolderList::Loading` renders the spinner beside a muted localized loading label (`"Loading folders…"` / `"Chargement des dossiers…"`):

```rust
// crates/bd-app/src/view.rs — target (status_line_for)
            .when(state.busy, |line| {
                line.child(Spinner::new().small().color(palette.muted).ease(gpui_kit::linear))
            })
```

```rust
// crates/bd-app/src/view.rs — target (page_account FolderList::Loading)
                FolderList::Idle | FolderList::Loading => folders.child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .gap_2()
                        .items_center()
                        .child(Spinner::new().small().color(palette.muted).ease(gpui_kit::linear))
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.muted)
                                .child(text(t!("folders.loading"))),
                        ),
                ),
```

## Repo conventions to follow

- Every user-visible string must exist in both `crates/bd-app/locales/en.yml` and `crates/bd-app/locales/fr.yml`; `i18n::tests::english_and_french_locales_have_identical_keys` enforces exact key parity.
- French typography uses typographic ellipsis `…` (`U+2026`).

## Steps

1. In `crates/bd-app/locales/en.yml` under `folders:`, add `loading: "Loading folders…"`.
2. In `crates/bd-app/locales/fr.yml` under `folders:`, add `loading: "Chargement des dossiers…"`.
3. In `crates/bd-app/src/view.rs:648`, chain `.ease(gpui_kit::linear)` onto `Spinner::new().small().color(palette.muted)`.
4. In `crates/bd-app/src/view.rs:2674-2679`, chain `.ease(gpui_kit::linear)` onto the spinner and add the `gap_2().items_center()` + muted `t!("folders.loading")` label.

## Boundaries

- Do NOT modify `gpui-component` or add new dependencies.
- Do NOT change spinner size, color, or speed (`0.8s`).
- Do NOT touch any other loading state or card layout.

## Verification

- **Mechanical**:
  ```sh
  cargo test --offline -p bd-app
  cargo clippy --offline -p bd-app --lib -- -D warnings
  cargo clippy --offline -p bd-app --features mac-host --lib -- -D warnings
  ```
  `i18n::tests::english_and_french_locales_have_identical_keys` passes; 0 Clippy warnings.
- **Feel check**:
  1. Trigger a busy state (e.g., `Refresh` or `Choose folders` while loading) with OS Reduce Motion OFF: confirm the spinner rotates smoothly at constant angular velocity with no pause/stutter per revolution.
  2. Enable OS Reduce Motion and open `Choose folders` while loading: confirm the loading state still reads unmistakably via `"Loading folders…"` / `"Chargement des dossiers…"` even though rotation is frozen.
- **Done when**: Both spinners use `gpui_kit::linear` and `FolderList::Loading` displays its localized label in English and French.
