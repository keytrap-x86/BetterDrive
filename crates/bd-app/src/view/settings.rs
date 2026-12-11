//! App settings page (appearance, language, notifications, updates, OneDrive, diagnostics).

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex, Icon};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, rems, AnyElement, Context, FontWeight, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window,
};
use rust_i18n::t;

use crate::i18n::Language;
use crate::scale::{MAX_ZOOM_PERCENT, MIN_ZOOM_PERCENT};
use crate::settings::{Appearance, LogLevel, UiZoom};
use crate::theme::Tokens;
use crate::ui::{
    actions, animated_switch, btn_ghost, btn_icon_compact, btn_primary, btn_secondary, card, detail, disclosure_header,
    divider, filter_toggle, heading, row, section, segmented, state_detail, ButtonCursorExt as _,
};

use super::components::{animated_disclosure, issues_url, logo, source_url, text, wordmark};
use super::MainView;

impl MainView {
    pub(super) fn page_settings(
        &mut self,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut sections: Vec<AnyElement> = Vec::new();
        let (appearance, language, launch_at_login, settings) = {
            let state = self.app.read(cx);
            (
                state.settings.appearance,
                state.settings.language,
                state.updates.launch_at_login,
                state.settings.clone(),
            )
        };

        let appearance_idx = match appearance {
            Appearance::System => 0,
            Appearance::Light => 1,
            Appearance::Dark => 2,
        };
        let view_appearance = cx.entity().clone();
        let appearance_choice = segmented(
            "appearance",
            vec![
                ("appearance-system", text(t!("theme.system"))),
                ("appearance-light", text(t!("theme.light"))),
                ("appearance-dark", text(t!("theme.dark"))),
            ],
            appearance_idx,
            palette,
            window,
            cx,
            move |index, window, cx| {
                let choice = match index {
                    0 => Appearance::System,
                    1 => Appearance::Light,
                    2 => Appearance::Dark,
                    _ => return,
                };
                view_appearance.update(cx, |this, cx| {
                    this.app.update(cx, |s, cx| s.set_appearance(choice, cx));
                });
                crate::apply_appearance(choice, Some(window), cx);
            },
        );

        let language_idx = match language {
            Language::Auto => 0,
            Language::En => 1,
            Language::Fr => 2,
        };
        let view_language = cx.entity().clone();
        let language_choice = segmented(
            "language",
            vec![
                ("language-auto", text(t!("language.auto"))),
                ("language-en", "English".into()),
                ("language-fr", "Français".into()),
            ],
            language_idx,
            palette,
            window,
            cx,
            move |index, _, cx| {
                let choice = match index {
                    0 => Language::Auto,
                    1 => Language::En,
                    2 => Language::Fr,
                    _ => return,
                };
                view_language.update(cx, |this, cx| {
                    this.app.update(cx, |s, cx| s.set_language(choice, cx));
                });
            },
        );

        let view_login = cx.entity().clone();
        let sw_login = animated_switch(
            "launch-at-login",
            launch_at_login,
            false,
            palette,
            window,
            cx,
            move |wanted, _, cx| {
                view_login.update(cx, |this, cx| {
                    this.app.update(cx, |s, cx| s.set_launch_at_login(wanted, cx));
                });
            },
        );

        let ui_zoom = settings.ui_zoom;
        let system_scale = crate::scale::cached_system_scale(cx);
        let effective_pct = ui_zoom.effective_percent(system_scale);
        let shortcut_hint = if cfg!(target_os = "macos") {
            "⌘ +/-"
        } else {
            "Ctrl +/-"
        };
        let zoom_detail = if ui_zoom.is_system() {
            text(t!("zoom.follows_system", pct = effective_pct, shortcut = shortcut_hint))
        } else {
            text(t!("zoom.custom", shortcut = shortcut_hint))
        };
        let view_zoom_system = cx.entity().clone();
        let zoom_system_pill = filter_toggle(
            "text-size-system",
            text(t!("zoom.system")),
            ui_zoom.is_system(),
            palette,
            window,
            cx,
            move |window, cx| {
                view_zoom_system.update(cx, |this, cx| {
                    this.app.update(cx, |s, cx| s.set_ui_zoom(UiZoom::System, cx));
                });
                crate::scale::apply_text_scale(UiZoom::System, Some(window), cx);
            },
        );
        let can_zoom_out = effective_pct > MIN_ZOOM_PERCENT;
        let can_zoom_in = effective_pct < MAX_ZOOM_PERCENT;
        let zoom_stepper = h_flex()
            .items_center()
            .p(px(2.))
            .gap_0p5()
            .rounded(px(8.))
            .bg(palette.segment_track)
            .border_1()
            .border_color(palette.border_subtle)
            .child(
                btn_icon_compact("text-size-dec", IconName::Minus, text(t!("zoom.out")))
                    .disabled_cursor(!can_zoom_out)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let sys = crate::scale::cached_system_scale(cx);
                        let next = this.app.read(cx).settings.ui_zoom.step_down(sys);
                        this.app.update(cx, |s, cx| s.set_ui_zoom(next, cx));
                        crate::scale::apply_text_scale(next, Some(window), cx);
                    })),
            )
            .child(
                div()
                    .min_w(rems(3.5))
                    .px_1p5()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.fg)
                    .text_center()
                    .whitespace_nowrap()
                    .child(format!("{effective_pct}%")),
            )
            .child(
                btn_icon_compact("text-size-inc", IconName::Plus, text(t!("zoom.in")))
                    .disabled_cursor(!can_zoom_in)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let sys = crate::scale::cached_system_scale(cx);
                        let next = this.app.read(cx).settings.ui_zoom.step_up(sys);
                        this.app.update(cx, |s, cx| s.set_ui_zoom(next, cx));
                        crate::scale::apply_text_scale(next, Some(window), cx);
                    })),
            );
        let text_size_controls = h_flex()
            .flex_none()
            .items_center()
            .gap_2()
            .child(zoom_system_pill)
            .child(zoom_stepper);

        let general_card = card(palette)
            .child(row(IconName::Power, text(t!("settings.launch_at_login")), None, palette).child(sw_login))
            .child(divider(palette))
            .child(row(IconName::SunMoon, text(t!("settings.theme")), None, palette).child(appearance_choice))
            .child(divider(palette))
            .child(row(IconName::Languages, text(t!("settings.language")), None, palette).child(language_choice))
            .child(divider(palette))
            .child(
                row(
                    IconName::ALargeSmall,
                    text(t!("settings.text_size")),
                    detail(zoom_detail, palette.muted),
                    palette,
                )
                .child(text_size_controls),
            );
        sections.push(section(heading(text(t!("section.preferences")), palette), general_card).into_any_element());

        let mut notif_toggle = |id: &'static str,
                                icon: IconName,
                                title: SharedString,
                                explanation: SharedString,
                                on: bool,
                                change: fn(&mut crate::settings::Settings, bool)| {
            let view = cx.entity().clone();
            row(icon, title, detail(explanation, palette.muted), palette).child(animated_switch(
                id,
                on,
                false,
                palette,
                window,
                cx,
                move |next, _, cx| {
                    view.update(cx, |this, cx| {
                        this.app
                            .update(cx, |s, cx| s.set_notifications(|n| change(n, next), cx));
                    });
                },
            ))
        };
        let notif_card = card(palette)
            .child(notif_toggle(
                "notify-refused",
                IconName::CircleAlert,
                text(t!("notifications.refused")),
                text(t!("notifications.refused_detail")),
                settings.notify_refused,
                |n, on| n.notify_refused = on,
            ))
            .child(divider(palette))
            .child(notif_toggle(
                "notify-paused",
                IconName::Pause,
                text(t!("notifications.paused")),
                text(t!("notifications.paused_detail")),
                settings.notify_paused,
                |n, on| n.notify_paused = on,
            ))
            .child(divider(palette))
            .child(notif_toggle(
                "notify-sign-in",
                IconName::UserRound,
                text(t!("notifications.sign_in")),
                text(t!("notifications.sign_in_detail")),
                settings.notify_sign_in,
                |n, on| n.notify_sign_in = on,
            ));
        sections.push(section(heading(text(t!("page.notifications")), palette), notif_card).into_any_element());

        // Dedicated OneDrive migration section (above About) + About card with Diagnostics.
        let state = self.app.read(cx);
        let busy = state.busy;
        let version = state.updates.version.clone();
        let new_version = state.updates.new_version.clone();
        let update_note = state.updates.update_note.clone();
        let show_updates = state.updates.updates_available || state.updates.manual_updates;
        let can_expedite = state.can_expedite_update();
        let update_disabled = state.is_checking_updates() || state.is_installing_update();
        let takeover_active = self.accounts.read(cx).any_takeover_active(cx);
        let onedrive_stopped = state.migration.onedrive_stopped;
        let supports_migration = state.migration.supports_profile_migration;
        let migrated_folders = state.migration.migrated_folders.clone();
        let found_cloned = state.migration.onedrive.clone();
        let data_path = state.auth.data_path.clone();
        let open_diag = self.sync_ui.open_diagnostics;

        if crate::state::show_settings_onedrive_section(
            found_cloned.as_ref(),
            takeover_active,
            supports_migration,
            &migrated_folders,
        ) {
            let mut migration_card = card(palette);
            let mut has_prev = false;

            let show_onedrive_row = found_cloned.is_some() || takeover_active;
            if show_onedrive_row {
                let running = found_cloned.as_ref().is_some_and(|f| f.running);
                let active = found_cloned.as_ref().is_some_and(|f| f.running || f.autostart);
                let show_login_items =
                    crate::state::show_macos_login_items_button(found_cloned.as_ref(), cfg!(target_os = "macos"));
                migration_card = migration_card.child(
                    row(
                        IconName::Replace,
                        text(t!("onedrive.title")),
                        if takeover_active && !active {
                            state_detail(text(t!("onedrive.takeover_active")), palette.success, palette)
                        } else if onedrive_stopped && !active {
                            if cfg!(target_os = "macos") {
                                detail(text(t!("onedrive.stopped_macos")), palette.muted)
                            } else {
                                state_detail(text(t!("onedrive.stopped")), palette.muted.opacity(0.6), palette)
                            }
                        } else if onedrive_stopped && active {
                            let msg = if running {
                                t!("onedrive.restarted")
                            } else {
                                t!("onedrive.autostart_only")
                            };
                            state_detail(text(msg), palette.warning, palette)
                        } else if active {
                            state_detail(text(t!("onedrive.active")), palette.warning, palette)
                        } else {
                            state_detail(text(t!("onedrive.idle")), palette.muted.opacity(0.6), palette)
                        },
                        palette,
                    )
                    .when(show_login_items || active || onedrive_stopped || takeover_active, |r| {
                        r.child(
                            actions()
                                .when(show_login_items, |bar| {
                                    bar.child(
                                        btn_ghost("onedrive-login-items", palette, cx)
                                            .label(text(t!("onedrive.login_items")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.app.read(cx).open_login_items();
                                            })),
                                    )
                                })
                                .when(active, |bar| {
                                    let label = if !running && onedrive_stopped {
                                        t!("onedrive.disable_autostart")
                                    } else {
                                        t!("onedrive.stop")
                                    };
                                    bar.child(
                                        btn_secondary("stop-onedrive")
                                            .label(text(label))
                                            .disabled_cursor(busy)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.app.update(cx, |s, cx| s.stop_onedrive(cx));
                                            })),
                                    )
                                })
                                .when(onedrive_stopped || takeover_active, |bar| {
                                    let btn = if active {
                                        btn_ghost("restore-onedrive", palette, cx)
                                    } else {
                                        btn_secondary("restore-onedrive")
                                    };
                                    bar.child(
                                        btn.label(text(if takeover_active {
                                            t!("onedrive.revert_takeover")
                                        } else {
                                            t!("onedrive.restore")
                                        }))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                if takeover_active {
                                                    this.accounts.update(cx, |a, cx| a.revert_all_takeovers(cx));
                                                } else {
                                                    this.app.update(cx, |s, cx| s.restore_onedrive(cx));
                                                }
                                            },
                                        )),
                                    )
                                }),
                        )
                    }),
                );
                has_prev = true;
            }

            let redirected = found_cloned.as_ref().map(|f| f.redirected.clone()).unwrap_or_default();
            let redirected_owners: Vec<String> = found_cloned
                .as_ref()
                .map(|f| {
                    f.redirected_folders
                        .iter()
                        .filter_map(|pf| pf.account.clone())
                        .collect()
                })
                .unwrap_or_default();

            if supports_migration && (!redirected.is_empty() || !migrated_folders.is_empty()) {
                let migration_target = self.profile_migration_target(&redirected_owners, cx);
                if has_prev {
                    migration_card = migration_card.child(divider(palette));
                }
                let profile_row = if !redirected.is_empty() {
                    let folders_text = crate::state::format_profile_folders(&redirected);
                    let desc = if migration_target.is_some() {
                        t!("onedrive.profile_in_onedrive", folders = folders_text)
                    } else {
                        t!("onedrive.profile_enable_folder", folders = folders_text)
                    };
                    row(
                        IconName::Folder,
                        text(t!("onedrive.profile_title")),
                        state_detail(text(desc), palette.warning, palette),
                        palette,
                    )
                    .child(
                        actions()
                            .child(
                                btn_secondary("migrate-profile-folders")
                                    .label(text(t!("onedrive.profile_migrate")))
                                    .disabled_cursor(busy || migration_target.is_none())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some((data_dir, folder, email)) = migration_target.clone() {
                                            this.app.update(cx, |s, cx| {
                                                s.migrate_profile_folders(data_dir, folder, email, cx)
                                            });
                                        }
                                    })),
                            )
                            .when(!migrated_folders.is_empty(), |r| {
                                r.child(
                                    btn_ghost("restore-profile-folders", palette, cx)
                                        .label(text(t!("onedrive.profile_restore")))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.app.update(cx, |s, cx| s.restore_profile_folders(cx));
                                        })),
                                )
                            }),
                    )
                } else {
                    let folders_text = crate::state::format_profile_folders(&migrated_folders);
                    row(
                        IconName::Folder,
                        text(t!("onedrive.profile_title")),
                        state_detail(
                            text(t!("onedrive.profile_in_betterdrive", folders = folders_text)),
                            palette.success,
                            palette,
                        ),
                        palette,
                    )
                    .child(
                        btn_secondary("restore-profile-folders")
                            .label(text(t!("onedrive.profile_restore")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.update(cx, |s, cx| s.restore_profile_folders(cx));
                            })),
                    )
                };
                migration_card = migration_card.child(profile_row);
            }

            sections.push(
                section(heading(text(t!("section.onedrive_migration")), palette), migration_card).into_any_element(),
            );
        }

        let mut about_card = card(palette).child(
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
                        .child(logo(32.))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(wordmark(17., palette))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(palette.muted)
                                        .child(text(match &new_version {
                                            Some(new) => t!("about.version_new", version = version, new = new),
                                            None => t!("about.version", version = version),
                                        })),
                                )
                                .when_some(update_note, |column, note| {
                                    column.child(
                                        div()
                                            .text_xs()
                                            .text_color(if note.failed { palette.danger } else { palette.primary })
                                            .child(note.text),
                                    )
                                }),
                        ),
                )
                .child(
                    actions()
                        .when(show_updates, |bar| {
                            let btn = if can_expedite {
                                btn_primary("check-updates")
                            } else {
                                btn_secondary("check-updates")
                            };
                            bar.child(
                                btn.disabled_cursor(update_disabled)
                                    .label(text(if can_expedite {
                                        t!("about.install_now")
                                    } else {
                                        t!("about.check_updates")
                                    }))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.check_updates(cx))),
                                    ),
                            )
                        })
                        .child(
                            btn_ghost("report", palette, cx)
                                .label(text(t!("about.report")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.app.update(cx, |s, cx| s.open_url(&issues_url(), cx))
                                })),
                        )
                        .child(
                            btn_ghost("source", palette, cx)
                                .icon(Icon::new(IconName::ExternalLink))
                                .label("GitHub")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.app.update(cx, |s, cx| s.open_url(&source_url(), cx))
                                })),
                        ),
                ),
        );

        let show_diag_row = !data_path.is_empty();
        if show_diag_row {
            let view_diag = cx.entity().clone();
            about_card = about_card.child(divider(palette)).child(disclosure_header(
                "acc-diag",
                IconName::ScrollText,
                text(t!("section.diagnostics")),
                text(t!("section.diagnostics_summary")),
                open_diag,
                false,
                palette,
                window,
                cx,
                move |_, cx| {
                    view_diag.update(cx, |this, cx| {
                        this.sync_ui.open_diagnostics = !this.sync_ui.open_diagnostics;
                        cx.notify();
                    });
                },
            ));

            let (log_level, redact_pii) = {
                let app_s = &self.app.read(cx).settings;
                (
                    app_s.effective_log_level(chrono::Utc::now().timestamp()),
                    app_s.diagnostics_redact,
                )
            };
            let log_level_idx = match log_level {
                LogLevel::Info => 0,
                LogLevel::Debug => 1,
                LogLevel::Trace => 2,
            };
            let view_log_level = cx.entity().clone();
            let log_level_choice = segmented(
                "diag-log-level",
                vec![
                    ("diag-log-info", text(t!("about.log_level_info"))),
                    ("diag-log-debug", text(t!("about.log_level_debug"))),
                    ("diag-log-trace", text(t!("about.log_level_trace"))),
                ],
                log_level_idx,
                palette,
                window,
                cx,
                move |index, _, cx| {
                    let next = match index {
                        0 => LogLevel::Info,
                        1 => LogLevel::Debug,
                        2 => LogLevel::Trace,
                        _ => return,
                    };
                    view_log_level.update(cx, |this, cx| {
                        this.app.update(cx, |s, cx| s.set_log_level(next, cx));
                    });
                },
            );
            let view_redact = cx.entity().clone();
            let sw_redact = animated_switch(
                "diag-redact-pii",
                redact_pii,
                false,
                palette,
                window,
                cx,
                move |next, _, cx| {
                    view_redact.update(cx, |this, cx| {
                        this.app.update(cx, |s, cx| s.set_diagnostics_redact(next, cx));
                    });
                },
            );

            if let Some(panel) = animated_disclosure("panel-diag", open_diag, window, cx, |cx| {
                let mut inner = v_flex()
                    .rounded_b(px(11.))
                    .bg(palette.canvas.opacity(if palette.dark { 0.40 } else { 0.50 }))
                    .border_t_1()
                    .border_color(palette.border_subtle)
                    .child(
                        row(
                            IconName::FileText,
                            text(t!("about.log_level")),
                            detail(text(t!("about.log_level_detail")), palette.muted),
                            palette,
                        )
                        .child(log_level_choice),
                    )
                    .child(divider(palette))
                    .child(
                        row(
                            IconName::ShieldCheck,
                            text(t!("about.redact_pii")),
                            detail(text(t!("about.redact_pii_detail")), palette.muted),
                            palette,
                        )
                        .child(sw_redact),
                    )
                    .child(divider(palette))
                    .child(
                        row(
                            IconName::FolderOpen,
                            text(t!("about.debug_bundle")),
                            detail(text(t!("about.debug_bundle_detail")), palette.muted),
                            palette,
                        )
                        .child(
                            actions()
                                .gap_1p5()
                                .child(
                                    btn_ghost("open-logs-folder", palette, cx)
                                        .label(text(t!("about.open_logs_folder")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.app.update(cx, |a, cx| a.open_logs_folder(cx));
                                        })),
                                )
                                .child(
                                    btn_secondary("export-debug-bundle")
                                        .label(text(t!("about.export_bundle")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let snapshots = this.accounts.read(cx).debug_account_snapshots(cx);
                                            this.app.update(cx, |a, cx| a.export_debug_bundle(snapshots, cx));
                                        })),
                                ),
                        ),
                    );

                if !data_path.is_empty() {
                    inner = inner.child(divider(palette)).child(
                        h_flex()
                            .px_4()
                            .py_3()
                            .gap_x_2()
                            .gap_y_1p5()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .text_xs()
                                    .font_family(Tokens::mono_font())
                                    .text_color(palette.muted)
                                    .truncate()
                                    .child(data_path.clone()),
                            )
                            .child(
                                actions()
                                    .gap_1()
                                    .child(
                                        btn_ghost("about-open-data", palette, cx)
                                            .label(text(t!("folder.open")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.app.update(cx, |s, cx| s.open_data_folder(cx));
                                            })),
                                    )
                                    .child(
                                        btn_ghost("about-copy-data", palette, cx)
                                            .icon(Icon::new(IconName::Copy))
                                            .label(text(t!("item.copy_path")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.app.update(cx, |s, cx| s.copy_data_path(cx));
                                            })),
                                    )
                                    .child(
                                        btn_ghost("copy-diagnostics", palette, cx)
                                            .icon(Icon::new(IconName::Copy))
                                            .label(text(t!("about.copy_diagnostics")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.state.update(cx, |s, cx| s.copy_diagnostics(cx));
                                                if this.app != this.state {
                                                    this.app.update(cx, |a, cx| {
                                                        a.show_notice(t!("about.diagnostics_copied"), cx)
                                                    });
                                                }
                                            })),
                                    ),
                            ),
                    );
                }
                inner.into_any_element()
            }) {
                about_card = about_card.child(panel);
            }
        }

        sections.push(section(heading(text(t!("page.about")), palette), about_card).into_any_element());
        sections
    }
}
