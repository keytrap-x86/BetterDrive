//! La fenêtre : elle montre l'état et déclenche ses actions, rien d'autre.

use gpui_kit::component::{
    alert::Alert,
    button::{Button, ButtonVariants as _},
    group_box::{GroupBox, GroupBoxVariants as _},
    input::{Input, InputState},
    scroll::ScrollableElement as _,
    switch::Switch,
    tag::Tag,
    h_flex, v_flex, ActiveTheme, Disableable as _, Sizable as _,
};
use gpui_kit::{
    div, linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, rgb, svg, AppContext as _, Context, Entity,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _, Window,
};

use crate::state::AppState;

pub struct MainView {
    state: Entity<AppState>,
    write_folder: Entity<InputState>,
}

impl MainView {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let write_folder = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Dossier de test dans OneDrive").default_value("BetterDrive-Test")
        });
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        Self { state, write_folder }
    }

    /// Le nuage BetterDrive sur son dégradé « Orchidée ».
    fn logo(&self) -> impl IntoElement {
        div()
            .size(px(44.))
            .flex_none()
            .rounded(px(11.))
            .bg(linear_gradient(
                160.,
                linear_color_stop(rgb(0xFF8FD8), 0.),
                linear_color_stop(rgb(0x4B2BD6), 1.),
            ))
            .flex()
            .items_center()
            .justify_center()
            .child(svg().path("bd/cloud.svg").w(px(34.)).h(px(23.)).text_color(gpui_kit::white()))
    }

    fn card(title: &'static str) -> GroupBox {
        GroupBox::new().outline().title(title)
    }
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let busy = state.busy;
        let signed_in = state.signed_in;
        let folder_enabled = state.folder_enabled;
        let write_scope = state.write_scope.clone();
        let entity = self.state.clone();

        let header = h_flex()
            .gap_3()
            .child(self.logo())
            .child(
                v_flex()
                    .flex_1()
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("BetterDrive"))
                    .child(div().text_sm().text_color(muted).child("Ton OneDrive dans le gestionnaire de fichiers, sans la lourdeur.")),
            )
            .child(if signed_in { Tag::success().child("Connecté") } else { Tag::secondary().child("Non connecté") });

        let status = if state.failed {
            Alert::error("status", state.status.clone()).into_any_element()
        } else {
            Alert::info("status", state.status.clone()).into_any_element()
        };

        let account = Self::card("Compte OneDrive")
            .child(
                h_flex()
                    .gap_3()
                    .child(div().flex_1().text_sm().text_color(muted).child(if signed_in {
                        "Connecté. Les changements faits ailleurs arrivent tout seuls."
                    } else {
                        "Connecte ton compte Microsoft pour lister ton OneDrive."
                    }))
                    .child(
                        Button::new("sign-in")
                            .label(if signed_in { "Se reconnecter" } else { "Se connecter à OneDrive" })
                            .when(!signed_in, |b| b.primary())
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.sign_in(cx)))),
                    ),
            )
            .when_some(state.login_code.clone(), |card, code| {
                card.child(
                    v_flex()
                        .mt_3()
                        .gap_1()
                        .items_center()
                        .child(div().text_3xl().font_weight(FontWeight::BOLD).font_family(theme.mono_font_family.clone()).child(code))
                        .child(div().text_xs().text_color(muted).child("Code à saisir sur la page Microsoft (déjà copié)")),
                )
            });

        let folder = Self::card("Dossier dans le Finder")
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(h_flex().gap_2().child(div().text_sm().child("Dossier BetterDrive")).child(match folder_enabled {
                                Some(true) => Tag::success().small().child("Activé"),
                                Some(false) => Tag::secondary().small().child("Désactivé"),
                                None => Tag::secondary().small().child("État inconnu"),
                            }))
                            .child(div().text_xs().text_color(muted).child(match &state.last_sync {
                                Some(at) => SharedString::from(format!("Relecture de OneDrive toutes les 10 s, même fenêtre fermée. Dernière : {at}.")),
                                None => "Relecture de OneDrive toutes les 10 s, même fenêtre fermée.".into(),
                            })),
                    )
                    .child(
                        Button::new("refresh")
                            .label("Actualiser")
                            .disabled(busy || !signed_in)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.refresh(cx)))),
                    )
                    .child(if folder_enabled == Some(true) {
                        Button::new("folder-off")
                            .label("Retirer")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(false, cx))))
                    } else {
                        Button::new("folder-on")
                            .label("Activer")
                            .when(signed_in, |b| b.primary())
                            .disabled(busy || !signed_in)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(true, cx))))
                    }),
            );

        let writes = Self::card("Écriture (essai)")
            .child(
                h_flex()
                    .gap_2()
                    .child(match &write_scope {
                        Some(path) => Tag::warning().child(SharedString::from(format!("Autorisée dans « {path} » seulement"))),
                        None => Tag::secondary().child("Lecture seule partout"),
                    }),
            )
            .child(
                h_flex()
                    .mt_3()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.write_folder).disabled(busy || !signed_in)))
                    .child(
                        Button::new("allow-writes")
                            .label("Autoriser l'écriture dans ce dossier")
                            .disabled(busy || !signed_in)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let folder = this.write_folder.read(cx).value().to_string();
                                this.state.update(cx, |s, cx| s.allow_writes(&folder, cx));
                            })),
                    )
                    .child(
                        Button::new("forbid-writes")
                            .label("Lecture seule")
                            .disabled(busy || !signed_in || write_scope.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.forbid_writes(cx)))),
                    ),
            );

        let refusals = (!state.refusals.is_empty()).then(|| {
            GroupBox::new()
                .outline()
                .title(
                    h_flex()
                        .gap_2()
                        .child(div().text_color(theme.danger).child(SharedString::from(format!(
                            "Non envoyé sur OneDrive ({})",
                            state.refusals.len()
                        ))))
                        .child(
                            Button::new("clear-refusals")
                                .label("Effacer la liste")
                                .xsmall()
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.clear_refusals(cx)))),
                        ),
                )
                .child(
                    v_flex().gap_1().children(
                        state.refusals.iter().map(|refusal| {
                            div().id(refusal.key.clone()).text_sm().child(refusal.text.clone())
                        }),
                    ),
                )
        });

        let footer = v_flex()
            .gap_2()
            .child(
                Switch::new("launch-at-login")
                    .label("Lancer BetterDrive à l'ouverture de session")
                    .checked(state.launch_at_login)
                    .on_click(cx.listener(|this, wanted: &bool, _, cx| {
                        let wanted = *wanted;
                        this.state.update(cx, |s, cx| s.set_launch_at_login(wanted, cx));
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_xs().text_color(muted).child(SharedString::from(format!("Version {}", state.version))))
                    .child(
                        Button::new("check-updates")
                            .label("Rechercher des mises à jour…")
                            .xsmall()
                            .disabled(!state.updates_available)
                            .on_click(move |_, _, cx| {
                                let state = entity.clone();
                                state.update(cx, |s, cx| s.check_updates(cx))
                            }),
                    )
                    .when(!state.updates_available, |row| {
                        row.child(div().text_xs().text_color(muted).child("(désactivées dans cette version de développement)"))
                    }),
            )
            .child(div().text_xs().text_color(muted).child(SharedString::from(format!("Données : {}", state.data_path))));

        div().size_full().bg(theme.background).text_color(theme.foreground).child(
            v_flex()
                .size_full()
                .p_6()
                .gap_4()
                .overflow_y_scrollbar()
                .child(header)
                .child(status)
                .child(account)
                .child(folder)
                .child(writes)
                .children(refusals)
                .child(footer),
        )
    }
}
