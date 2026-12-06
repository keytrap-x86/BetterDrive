# Animation Improvement Plans

Self-contained implementation plans generated from the BetterDrive GPUI animation audit (commit `276134b`), calibrated to Emil Kowalski's motion philosophy and BetterDrive's calm enterprise Operate aesthetic.

High-frequency interactions (sidebar page switching, `Cmd/Ctrl+1..6`, account switching, `Cmd/Ctrl+P`, status-line progress ticks) are intentionally kept **instant** with zero animation.

## Plans

| # | Plan | Severity | Category | Depends on | Status |
| --- | --- | --- | --- | --- | --- |
| 001 | [Sync OS reduced-motion live and centralize motion tokens](001-system-reduced-motion-and-tokens.md) | HIGH | Accessibility / Cohesion & tokens | — | DONE |
| 002 | [Use linear easing on spinners and show loading text under reduced motion](002-spinner-linear-and-reduced-motion-label.md) | HIGH | Easing & duration / Accessibility | — | DONE |
| 003 | [Interruptible height reveals for Transfer rules and Choose folders](003-interruptible-disclosure-reveals.md) | MEDIUM | Missed opportunities / Interruptibility | `001` | DONE |
| 004 | [Subtle motion for notice banners, device-code reveal, and Setup Step 2 arrival](004-subtle-notice-codebox-and-setup-step.md) | LOW | Missed opportunities / Accessibility | `001`, `003` | DONE |

## Recommended Execution Order

1. **`001`** — Establishes live OS reduced-motion syncing on macOS/Windows (alongside Linux's D-Bus portal listener) and defines BetterDrive's shared motion tokens in `crates/bd-app/src/motion.rs`.
2. **`002`** — Independent quick win; fixes spinner easing (`linear`) and reduced-motion loading clarity in `Choose folders`.
3. **`003`** — Adds interruptible `Presence` + `MotionReveal` expand/collapse transitions for `Excluded files`, `Bandwidth limits`, and `Choose folders` using `001`'s tokens.
4. **`004`** — Adds subtle `Presence` + opacity-only reduced-motion fallback to notice banners, device-code arrival, and Setup Step 2.
