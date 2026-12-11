# BetterDrive Design System

BetterDrive is an everyday desktop sync utility for OneDrive and SharePoint built with Rust and GPUI. Its interface follows a calm **Operate-mode** aesthetic: high clarity, restrained chrome, tactile interactive feedback, and crisp legibility across long file paths, live transfer feeds, and settings screens.

All visual tokens and primitives live in two modules:
- [`crates/bd-app/src/theme.rs`](crates/bd-app/src/theme.rs) — Bundled typography registration, `Tokens` Light/Dark palette, and synchronized `gpui-kit` `Theme` overrides.
- [`crates/bd-app/src/ui.rs`](crates/bd-app/src/ui.rs) — Shared buttons, segmented controls, filter toggles, cards, rows, status pills, and empty states.

---

## 1. Typography

BetterDrive bundles **IBM Plex Sans** and **IBM Plex Mono** (SIL Open Font License 1.1) directly in `crates/bd-app/assets/fonts/` and registers them with GPUI at startup via `theme::register_fonts(cx)`.

- **Primary UI (`IBM Plex Sans`)**: Regular (400), Medium (500), SemiBold (600), Bold (700). Chosen for its technical precision, open apertures at `12–14px`, clear distinction between `I / l / 1`, and warm humanist character without the ubiquity of Inter or generic system defaults.
- **Technical / Tabular (`IBM Plex Mono`)**: Regular (400), Medium (500). Used for timestamps (`16:08`, `15:28:57`), log severity tags (`INFO`, `WARN`, `ERR`), sign-in device codes, and technical paths.

### Type Scale
| Role | Size | Weight | Color Token |
| :--- | :--- | :--- | :--- |
| Page title | `text_xl` (`20px`) | `SEMIBOLD` | `fg` |
| Onboarding / hero title | `text_base` / `text_lg` | `SEMIBOLD` | `fg` |
| Card row title / button label | `text_sm` (`14px`) | `MEDIUM` | `fg` |
| Section heading | `text_xs` (`12px`) | `SEMIBOLD` | `muted` |
| Secondary detail / path / metadata | `text_xs` (`12px`) | `NORMAL` | `muted` |
| Monospace timestamp / log level | `text_xs` (`12px`) | `NORMAL` / `MEDIUM` | `muted` / semantic |

---

## 2. Color System (Horizon Dusk)

BetterDrive uses the **Horizon Dusk** palette: calm twilight neutrals paired with Horizon Indigo (`primary`), Orchid Rose (`orchid`), and Warm Apricot (`apricot`) accents. Both modes guarantee at least **5:1** contrast for muted text on canvas and cards, and ensure hover fills never blend into the background.

### Surface & Border Hierarchy
| Token | Light | Dark | Role |
| :--- | :--- | :--- | :--- |
| `canvas` | `#F7F6FB` | `#0E0D16` | Window & page canvas |
| `sidebar` | `#F0EFF7` | `#13121E` | Left navigation rail |
| `surface` | `#FFFFFF` | `#191826` | Cards, popovers, active segmented pills |
| `surface_subtle` | `#F4F2FA` | `#222033` | Neutral icon tiles, code boxes, subtle chips |
| `segment_track` | `#EAE8F4` | `#141320` | Recessed track behind segmented controls |
| `row_hover` | `#EFEDF8` | `#232136` | Hover fill for list rows, sidebar items, log lines |
| `hover_subtle` | `#E6E3F3` | `#2B2840` | Hover fill for ghost buttons and inactive segments |
| `active_subtle` | `#DBD7EE` | `#35314E` | Pressed fill for subtle interactive surfaces |
| `border` | `#E3E0EE` | `#29263D` | Card outlines and rail separator (`1px`) |
| `border_strong` | `#CEC9DF` | `#3B3757` | Control outlines (secondary buttons, inputs, toggles) |
| `border_subtle` | `#ECE9F5` | `#211F33` | Inner card dividers and segmented track outlines |

### Ink & Semantic Tokens
| Token | Light | Dark | Role |
| :--- | :--- | :--- | :--- |
| `fg` | `#141223` | `#F3F2FA` | Primary text |
| `muted` | `#5E5A75` | `#9E99B8` | Secondary copy, headings, metadata |
| `icon` | `#696482` | `#9892B3` | Neutral icons |
| `primary` | `#564CE6` | `#817AFF` | Brand Indigo accent, active progress, focus |
| `primary_soft` | `primary @ 10%` | `primary @ 16%` | Active sidebar item, active filter pill |
| `primary_border` | `primary @ 34%` | `primary @ 42%` | Active filter pill hairline |
| `active_text` | `#4338CA` | `#B8B4FF` | High-contrast brand ink on tinted surfaces |
| `ring` | `#6366F1` | `#817AFF` | Keyboard focus ring color |
| `orchid` | `#D946B2` | `#F06BD2` | Secondary Orchid Rose accent (local storage bar, CPU sparkline) |
| `apricot` | `#EA7A2E` | `#FB9A55` | Tertiary Warm Apricot accent (network sparkline) |
| `success` | `#15803D` | `#4ADE80` | Connected / Live / synced status |
| `warning` | `#C2610C` | `#FBBF24` | Paused / throttled / warning state |
| `danger` | `#DC2626` | `#F87171` | Errors, refusals, destructive actions |

> **Theme Synchronization**: `theme::apply_theme(cx)` writes every surface, button, accent, popover, list, switch, and scrollbar token directly into `gpui-kit`'s global `Theme`. In particular, `theme.accent` (which drives `ButtonVariant::Ghost` hover backgrounds) is calibrated separately for Light (`#E6E3F3`) and Dark (`#454068`, rendered at 50% opacity by `gpui-kit`) so ghost buttons always reveal a crisp hover plate on both canvas and elevated cards.

---

## 3. Component Vocabulary (`ui.rs`)

### 3.1 Five-Role Button Taxonomy
Never construct raw `Button::new(...)` directly in views. Always choose one of the five semantic constructors:

1. **`btn_primary(id)` / `btn_primary_lg(id)`** — Solid Horizon Indigo CTA (`#564CE6` light / `#635BFF` dark; hover `#473DD4` / `#756EFF`; active `#3B31BD` / `#5249EA`). Reserved strictly for one primary action per flow (e.g. *Sign in*, *Choose folder*, *Enable*). Never used for tabs or list filters.
2. **`btn_secondary(id)`** — Bordered neutral surface button (`#FFFFFF` light / `#211F33` dark) with distinct hover (`#F2F0FA` / `#2B2840`) and active (`#E8E5F5` / `#35314E`) fills. Default for settings row actions (*Open folder*, *Pause*, *Change*, *Check for updates*, *Cancel*).
3. **`btn_ghost(id)`** — Quiet inline / toolbar action (*Refresh*, *Clear list*, *Copy*, *Pause logs*, *Open data folder*) with `px_2p5` padding and a clearly visible hover pill on both canvas and cards.
4. **`btn_danger(id)`** — Solid crimson destructive confirmation (*Unlink*, *Remove folder*). Always gated behind a two-step inline confirmation paired with `btn_secondary` (*Cancel*).
5. **`btn_icon(id, icon)`** — Compact square ghost icon button (`xsmall`) for row overflow menus (`...`), sidebar add-account (`+`), and dismiss triggers (`×`).

**Pointer Cursor Rule**: Every enabled button, segmented option, filter toggle, switch (`switch_control`), checkbox (`checkbox_control`), sidebar item, and clickable list row displays `cursor_pointer()`. When a control is disabled, `.disabled_cursor(disabled)` switches it back to `cursor_default()`.

### 3.2 Segmented Controls & Filter Toggles
- **`segmented(id, options, active_index, tokens, on_select)`** — Recessed track (`segment_track` + `border_subtle`, `9px` radius, `3px` padding) containing an elevated active pill (`surface` + `border` + `SEMIBOLD` text) and quiet inactive options that light up with `hover_subtle` on hover. Used uniformly for *Transfers / Logs*, *All / Errors*, *All / Warnings / Errors*, *Appearance*, and *Language*.
- **`filter_toggle(id, label, active, tokens, on_click)`** — Toggleable filter chip (e.g. *This account / All accounts*). Uses a calm `primary_soft` + `primary_border` + `active_text` tint when active and a bordered neutral pill when inactive, avoiding visual competition with primary CTAs.

### 3.3 Cards, Rows, Lists & Empty States
- **`card(tokens)`** — `12px` radius, `1px` `border`, `surface` fill, `overflow_hidden`.
- **`heading(title, tokens)` + `section(heading, card)`** — Tight `6px` (`gap_1p5`) coupling between heading and card, `24px` (`gap_6`) between sections on scrolling pages (`16px` on full-height virtualized pages).
- **`row` / `tinted_row`** — Standard `px_4 py_3 gap_3` layout with a `32px` rounded (`8px`) `icon_tile`, two-line title/detail stack, and right-aligned control slot.
- **`divider(tokens)`** — `1px` `border_subtle` hairline inset `44px` (`16px` padding + `16px` icon + `12px` gap) to align cleanly with row titles; full-bleed (`ml_0`) only above disclosure sub-panels, and `ml_4` inside dense timestamped feeds.
- **`status_pill(dot_color, label)`** — Compact `28px`-tall tinted badge with `7px` status dot (used for *Live / Paused* in Logs).
- **`empty_state(icon, title, subtitle, tokens)`** — Standardized `px_4 py_4 gap_3` empty state with `32px` neutral `icon_tile`, medium title, muted explanation, and optional trailing action buttons.
- **Interactive List Rows** — Activity feed rows, live log rows, and folder picker rows apply `.hover(|s| s.bg(tokens.row_hover))` so hover targets and right-click context menus feel responsive.

---

## 4. Layout & Geometry Tokens
- **Sidebar width**: `248px` default / `212px` compact (`< 860px`) (`sidebar` fill + `1px` right `border`).
- **Content column**: `max_w(760px)`, `24px` (`px_6`) default / `16px` (`px_4`) compact horizontal padding.
- **Border radii**: `12px` cards/notices, `9px` segmented tracks, `8px` icon tiles/sidebar pills/large CTAs, `7px` compact buttons, `6px` inner segmented pills/icon buttons/chips, `4px` context menu item hovers & inline log-level tags.
- **Motion**: Fast, calm transitions (`180ms` disclosure ease-out-quint, `160ms` notice fade/collapse) with zero decorative bounce.
