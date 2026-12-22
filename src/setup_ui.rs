//! Les fenêtres d'installation et de désinstallation, au style de Mixeur.
//!
//!  - `mixeur.exe --setup` : l'assistant (bienvenue → emplacement → options → terminé) ;
//!  - `mixeur.exe --uninstall` : la désinstallation, avec une case claire pour les réglages.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;

use eframe::egui::{
    self, Align, Align2, Color32, Frame, Layout, Margin, Rect, RichText, Sense, Stroke, Ui, pos2,
    vec2,
};
use egui_phosphor::regular as icon;

use crate::lang::tr;
use crate::install::{self, Options};
use crate::motion::{self, mix};
use crate::theme::*;
use crate::widgets;
use crate::{config, filepick, logo, startup};

/// Ouvre une petite fenêtre fixe avec le thème de Mixeur.
pub fn run(
    title: &str,
    size: [f32; 2],
    app: impl FnOnce() -> Box<dyn eframe::App>,
) -> eframe::Result {
    let accent = config::load()
        .and_then(|c| c.accent)
        .unwrap_or(PALETTE[0].1);
    set_accent_value(accent);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size(size)
            .with_resizable(false)
            .with_maximize_button(false)
            .with_icon(Arc::new(egui::IconData {
                rgba: logo::logo_rgba(64, accent),
                width: 64,
                height: 64,
            })),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        title,
        options,
        Box::new(move |cc| {
            crate::theme::install(&cc.egui_ctx);
            Ok(app())
        }),
    )
}

/// En-tête commun : logo, titre, sous-titre.
fn header(ui: &mut Ui, logo_tex: &mut Option<egui::TextureHandle>, title: &str, sub: &str) {
    ui.horizontal(|ui| {
        let tex = logo_tex.get_or_insert_with(|| {
            ui.ctx().load_texture(
                "logo",
                egui::ColorImage::from_rgba_unmultiplied(
                    [96, 96],
                    &logo::logo_rgba(96, accent_rgb()),
                ),
                egui::TextureOptions::LINEAR,
            )
        });
        let (r, _) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::hover());
        ui.painter().image(
            tex.id(),
            r,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        ui.add_space(4.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).font(semibold(20.0)).color(TEXT));
            ui.label(RichText::new(sub).size(13.0).color(TEXT_MUTED));
        });
    });
}

/// Une option à cocher : titre, explication, interrupteur à droite.
fn option_row(ui: &mut Ui, ic: &str, title: &str, sub: &str, on: &mut bool) {
    let lit = motion::toward(ui, ("option", title), *on);
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(
            1.0,
            mix(BORDER, accent().gamma_multiply(0.5), lit),
        ))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(ic).size(18.0).color(mix(
                    TEXT_MUTED,
                    accent(),
                    lit,
                )));
                ui.add_space(4.0);
                // Texte limité en largeur : il passe à la ligne au lieu de pousser l'interrupteur.
                let text_w = ui.available_width() - 56.0;
                ui.vertical(|ui| {
                    ui.set_max_width(text_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(title).font(semibold(13.5)).color(TEXT));
                    if !sub.is_empty() {
                        ui.label(RichText::new(sub).size(12.0).color(TEXT_MUTED));
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    widgets::switch(ui, on);
                });
            });
        });
}

/// Points d'étape (●●○○).
fn steps(ui: &mut Ui, current: usize, total: usize) {
    let (r, _) = ui.allocate_exact_size(vec2(total as f32 * 18.0, 10.0), Sense::hover());
    let at = motion::follow(ui, "etapes", current as f32, 0.26);
    for i in 0..total {
        let c = pos2(r.left() + 5.0 + i as f32 * 18.0, r.center().y);
        // 1 = l'étape en cours (le point allongé), qui passe de l'un à l'autre.
        let w = (1.0 - (i as f32 - at).abs()).max(0.0);
        let rest = if i < current {
            accent().gamma_multiply(0.6)
        } else {
            BORDER_STRONG
        };
        ui.painter().rect_filled(
            Rect::from_center_size(c + vec2(4.0 * w, 0.0), vec2(8.0 + 10.0 * w, 8.0)),
            4.0,
            mix(rest, accent(), w),
        );
    }
}

/// Le dossier où se trouve l'exécutable lancé par MixeurSetup (dans %TEMP%) : à effacer à la fin.
fn temp_payload_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let temp = std::env::temp_dir();
    exe.starts_with(&temp)
        .then(|| exe.parent().map(PathBuf::from))?
}

// ═══════════════════════════ installation ═══════════════════════════

pub struct SetupApp {
    /// Mise à jour automatique (`--update`) : aucune question, même dossier et mêmes options.
    update: bool,
    step: usize,
    dir: String,
    upgrade: bool,
    desktop: bool,
    start_menu: bool,
    autostart: bool,
    launch: bool,
    error: Option<String>,
    picking: Option<JoinHandle<Option<PathBuf>>>,
    job: Option<JoinHandle<Result<PathBuf, String>>>,
    installed: Option<PathBuf>,
    logo: Option<egui::TextureHandle>,
}

impl SetupApp {
    pub fn new(update: bool) -> Self {
        let existing = install::existing_install();
        let dir = existing
            .clone()
            .or_else(startup::default_install_dir)
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        let mut app = SetupApp {
            update,
            // (Debug : MIXEUR_SETUP_STEP=1 ou 2 ouvre une étape, pour les captures d'écran.)
            step: if cfg!(debug_assertions) {
                std::env::var("MIXEUR_SETUP_STEP")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            } else {
                0
            },
            dir,
            upgrade: existing.is_some(),
            desktop: true,
            start_menu: true,
            autostart: true,
            launch: true,
            error: None,
            picking: None,
            job: None,
            installed: None,
            logo: None,
        };
        if update {
            // On repart de l'installation en place, et on y va directement.
            let opts = install::current_options();
            app.desktop = opts.desktop;
            app.start_menu = opts.start_menu;
            app.autostart = opts.autostart;
            app.step = 3;
            let dir = PathBuf::from(app.dir.trim());
            app.job = Some(std::thread::spawn(move || install::install_to(&dir, opts)));
        }
        app
    }

    fn close(&self, ctx: &egui::Context) {
        if let Some(d) = temp_payload_dir() {
            install::delete_after_exit(&d);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn welcome(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new(if self.upgrade {
                tr("Mixeur est déjà installé sur ce PC : cet assistant va le mettre à jour, en gardant \
                 tes réglages.")
            } else {
                tr("Cet assistant va installer Mixeur sur ton PC, pour ton compte, sans droits \
                 administrateur.")
            })
            .color(TEXT),
        );
        ui.add_space(14.0);
        for (ic, t) in [
            (
                icon::SLIDERS_HORIZONTAL,
                tr("Égaliseur pour ton casque et ton micro, directement dans Windows"),
            ),
            (
                icon::MICROPHONE_STAGE,
                tr("Effets de voix, suppression de bruit, autotune"),
            ),
            (
                icon::SQUARES_FOUR,
                tr("Soundboard avec raccourcis qui marchent même en jeu"),
            ),
            (
                icon::FEATHER,
                tr("Léger : ~13 Mo, presque rien quand il tourne en fond"),
            ),
        ] {
            ui.horizontal(|ui| {
                ui.label(RichText::new(ic).size(16.0).color(accent()));
                ui.label(RichText::new(t).color(TEXT_MUTED));
            });
            ui.add_space(2.0);
        }
    }

    fn location(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new(tr("Où installer Mixeur ?"))
                .font(semibold(15.0))
                .color(TEXT),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(tr("Le dossier proposé convient très bien. Tu peux en choisir un autre dans ton dossier personnel ou sur un autre disque."))
                .size(12.5)
                .color(TEXT_MUTED),
        );
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.dir)
                    .font(mono(12.5))
                    .desired_width(ui.available_width() - 130.0)
                    .margin(Margin::symmetric(10, 8)),
            );
            if r.changed() {
                self.error = None;
            }
            let busy = self.picking.is_some();
            if ui
                .add_enabled_ui(!busy, |ui| {
                    widgets::primary_button(ui, icon::FOLDER_OPEN, tr("Parcourir…"), false)
                })
                .inner
                .clicked()
            {
                self.picking = Some(std::thread::spawn(filepick::pick_folder));
            }
        });
        if self.picking.as_ref().is_some_and(|j| j.is_finished())
            && let Some(Some(p)) = self.picking.take().and_then(|j| j.join().ok())
        {
            // On range Mixeur dans son propre sous-dossier.
            let p = if p
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("Mixeur"))
            {
                p
            } else {
                p.join("Mixeur")
            };
            self.dir = p.display().to_string();
            self.error = None;
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(icon::HARD_DRIVES).color(TEXT_FAINT));
            ui.label(
                RichText::new(tr("Espace nécessaire : environ 13 Mo"))
                    .size(12.0)
                    .color(TEXT_FAINT),
            );
        });
        if let Some(e) = &self.error {
            ui.add_space(8.0);
            widgets::notice(ui, icon::WARNING_CIRCLE, DANGER, e);
        }
    }

    fn options(&mut self, ui: &mut Ui) {
        ui.label(RichText::new(tr("Options")).font(semibold(15.0)).color(TEXT));
        ui.add_space(8.0);
        option_row(
            ui,
            icon::DESKTOP,
            tr("Raccourci sur le bureau"),
            tr("Une icône Mixeur sur ton bureau."),
            &mut self.desktop,
        );
        ui.add_space(6.0);
        option_row(
            ui,
            icon::LIST,
            tr("Raccourci dans le menu Démarrer"),
            tr("Pour retrouver Mixeur en tapant son nom."),
            &mut self.start_menu,
        );
        ui.add_space(6.0);
        option_row(
            ui,
            icon::POWER,
            tr("Lancer Mixeur avec Windows (conseillé)"),
            tr("Caché près de l'horloge : soundboard et raccourcis toujours prêts."),
            &mut self.autostart,
        );
    }

    fn finished(&mut self, ui: &mut Ui) {
        match (&self.job, &self.installed, &self.error) {
            (Some(_), _, _) => {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(if self.update {
                            tr("Mise à jour en cours…")
                        } else {
                            tr("Installation en cours…")
                        })
                        .color(TEXT_MUTED),
                    );
                });
            }
            (None, Some(exe), _) => {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(icon::CHECK_CIRCLE).size(26.0).color(accent()));
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(tr("Mixeur est installé"))
                                .font(semibold(16.0))
                                .color(TEXT),
                        );
                        ui.label(
                            RichText::new(exe.display().to_string())
                                .font(mono(11.5))
                                .color(TEXT_FAINT),
                        );
                    });
                });
                ui.add_space(14.0);
                ui.label(
                    RichText::new(
                        tr("Au premier lancement, un écran d'accueil t'aidera à brancher Mixeur sur ton \
                         casque et ton micro. Pour le désinstaller : Paramètres de Windows → \
                         Applications → Applications installées → Mixeur."),
                    )
                    .size(12.5)
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);
                option_row(
                    ui,
                    icon::PLAY,
                    tr("Lancer Mixeur maintenant"),
                    "",
                    &mut self.launch,
                );
            }
            (None, None, Some(e)) => {
                widgets::notice(ui, icon::WARNING_CIRCLE, DANGER, e);
            }
            _ => {}
        }
    }
}

impl eframe::App for SetupApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.job.as_ref().is_some_and(|j| j.is_finished()) {
            match self.job.take().and_then(|j| j.join().ok()) {
                Some(Ok(exe)) => self.installed = Some(exe),
                Some(Err(e)) => self.error = Some(e),
                None => self.error = Some(tr("Erreur interne pendant l'installation.").into()),
            }
        }
        if self.job.is_some() || self.picking.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        // Mise à jour réussie : on relance le nouveau Mixeur et on s'en va.
        // `take` : une seule fois ! La fenêtre dessine encore une image ou deux avant de se
        // fermer, et relançait un deuxième Mixeur.
        if self.update
            && let Some(exe) = self.installed.take()
        {
            let _ = std::process::Command::new(exe).spawn();
            self.close(&ctx);
            return;
        }

        egui::Panel::bottom("footer")
            .exact_size(64.0)
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .inner_margin(Margin::symmetric(24, 0))
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    steps(ui, self.step, 4);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match self.step {
                            0 | 1 => {
                                if widgets::primary_button(ui, icon::ARROW_RIGHT, tr("Suivant"), true)
                                    .clicked()
                                {
                                    if self.step == 1 {
                                        match install::check_writable(&PathBuf::from(
                                            self.dir.trim(),
                                        )) {
                                            Ok(()) => self.step = 2,
                                            Err(e) => self.error = Some(e),
                                        }
                                    } else {
                                        self.step = 1;
                                    }
                                }
                            }
                            2 => {
                                let label = if self.upgrade {
                                    tr("Mettre à jour")
                                } else {
                                    tr("Installer")
                                };
                                if widgets::primary_button(ui, icon::DOWNLOAD_SIMPLE, label, true)
                                    .clicked()
                                {
                                    let dir = PathBuf::from(self.dir.trim());
                                    let opts = Options {
                                        desktop: self.desktop,
                                        start_menu: self.start_menu,
                                        autostart: self.autostart,
                                    };
                                    self.error = None;
                                    self.step = 3;
                                    self.job = Some(std::thread::spawn(move || {
                                        install::install_to(&dir, opts)
                                    }));
                                }
                            }
                            _ => {
                                let done = self.job.is_none();
                                if ui
                                    .add_enabled_ui(done, |ui| {
                                        widgets::primary_button(ui, icon::CHECK, tr("Terminer"), true)
                                    })
                                    .inner
                                    .clicked()
                                {
                                    if self.launch
                                        && let Some(exe) = &self.installed
                                    {
                                        let _ = std::process::Command::new(exe)
                                            .arg("--welcome")
                                            .spawn();
                                    }
                                    self.close(&ctx);
                                }
                            }
                        }
                        if self.step == 0 {
                            if widgets::primary_button(ui, icon::X, tr("Annuler"), false).clicked() {
                                self.close(&ctx);
                            }
                        } else if (1..=2).contains(&self.step)
                            && widgets::primary_button(ui, icon::ARROW_LEFT, tr("Retour"), false)
                                .clicked()
                        {
                            self.step -= 1;
                            self.error = None;
                        }
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(28, 24)),
            )
            .show(ui, |ui| {
                let sub = match self.step {
                    0 => {
                        if self.upgrade {
                            tr("Mise à jour")
                        } else {
                            tr("Installation")
                        }
                    }
                    1 => tr("Étape 1 sur 3 · Emplacement"),
                    2 => tr("Étape 2 sur 3 · Options"),
                    _ => tr("Étape 3 sur 3 · Installation"),
                };
                header(ui, &mut self.logo, "Mixeur", sub);
                ui.add_space(20.0);
                motion::page(ui, "etape", self.step, |ui| match self.step {
                    0 => self.welcome(ui),
                    1 => self.location(ui),
                    2 => self.options(ui),
                    _ => self.finished(ui),
                });
            });
    }
}

// ═══════════════════════════ désinstallation ═══════════════════════════

pub struct UninstallApp {
    remove_settings: bool,
    job: Option<JoinHandle<Result<(), String>>>,
    result: Option<Result<(), String>>,
    logo: Option<egui::TextureHandle>,
}

impl UninstallApp {
    pub fn new() -> Self {
        UninstallApp {
            remove_settings: false,
            job: None,
            result: None,
            logo: None,
        }
    }

    fn close(&self, ctx: &egui::Context) {
        // Désinstallé depuis le dossier installé : on l'efface après notre sortie.
        if matches!(self.result, Some(Ok(())))
            && let (Ok(exe), Some(dir)) = (std::env::current_exe(), startup::install_dir())
            && exe.starts_with(&dir)
        {
            install::delete_after_exit(&dir);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

impl eframe::App for UninstallApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.job.as_ref().is_some_and(|j| j.is_finished()) {
            self.result = self.job.take().and_then(|j| j.join().ok());
        }
        if self.job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }

        egui::Panel::bottom("footer")
            .exact_size(64.0)
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .inner_margin(Margin::symmetric(24, 0))
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match (&self.job, &self.result) {
                            (None, None) => {
                                // Bouton rouge : c'est une suppression.
                                let r = ui
                                    .scope(|ui| {
                                        let galley = ui.painter().layout_no_wrap(
                                            tr("Désinstaller").into(),
                                            semibold(13.0),
                                            TEXT,
                                        );
                                        let (rect, resp) = ui.allocate_exact_size(
                                            vec2(galley.size().x + 50.0, 32.0),
                                            Sense::click(),
                                        );
                                        let fill = if resp.hovered() {
                                            DANGER.gamma_multiply(0.85)
                                        } else {
                                            DANGER
                                        };
                                        ui.painter().rect_filled(rect, RADIUS, fill);
                                        ui.painter().text(
                                            pos2(rect.left() + 14.0, rect.center().y),
                                            Align2::LEFT_CENTER,
                                            icon::TRASH,
                                            body(15.0),
                                            BG,
                                        );
                                        ui.painter().galley(
                                            pos2(
                                                rect.left() + 36.0,
                                                rect.center().y - galley.size().y / 2.0,
                                            ),
                                            galley,
                                            BG,
                                        );
                                        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                                    })
                                    .inner;
                                if r.clicked() {
                                    let remove = self.remove_settings;
                                    self.job = Some(std::thread::spawn(move || {
                                        install::uninstall(remove)
                                    }));
                                }
                                if widgets::primary_button(ui, icon::X, tr("Annuler"), false).clicked()
                                {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            }
                            (Some(_), _) => {}
                            (None, Some(_)) => {
                                if widgets::primary_button(ui, icon::CHECK, tr("Fermer"), true)
                                    .clicked()
                                {
                                    self.close(&ctx);
                                }
                            }
                        }
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin::symmetric(28, 24)))
            .show(ui, |ui| {
                header(ui, &mut self.logo, tr("Désinstaller Mixeur"), tr("Tout remettre comme avant"));
                ui.add_space(18.0);
                match (&self.job, &self.result) {
                    (None, None) => {
                        ui.label(RichText::new(tr("Ce qui va être retiré :")).color(TEXT));
                        ui.add_space(6.0);
                        for (ic, t) in [
                            (icon::SPEAKER_HIGH, tr("Mixeur de ton casque, ton micro et tes enceintes : le son de Windows redevient exactement comme avant")),
                            (icon::LINK, tr("Les raccourcis et le lancement avec Windows")),
                            (icon::APP_WINDOW, tr("Le programme Mixeur")),
                        ] {
                            ui.horizontal_top(|ui| {
                                ui.label(RichText::new(ic).size(15.0).color(TEXT_MUTED));
                                ui.vertical(|ui| {
                                    ui.set_max_width(ui.available_width());
                                    ui.label(RichText::new(t).size(12.5).color(TEXT_MUTED));
                                });
                            });
                        }
                        ui.add_space(14.0);
                        option_row(
                            ui,
                            icon::FLOPPY_DISK,
                            tr("Effacer aussi mes réglages"),
                            tr("Sons de la soundboard, égaliseur, raccourcis, couleur. Laisse décoché si tu \
                             comptes réinstaller Mixeur : tu les retrouveras."),
                            &mut self.remove_settings,
                        );
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(tr("Windows va te demander une autorisation (fenêtre UAC) pour retirer Mixeur de tes périphériques audio : clique Oui."))
                                .size(12.0)
                                .color(TEXT_FAINT),
                        );
                    }
                    (Some(_), _) => {
                        ui.add_space(30.0);
                        ui.vertical_centered(|ui| {
                            ui.spinner();
                            ui.add_space(8.0);
                            ui.label(RichText::new(tr("Désinstallation… valide la fenêtre Windows si elle apparaît.")).color(TEXT_MUTED));
                        });
                    }
                    (None, Some(Ok(()))) => {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon::CHECK_CIRCLE).size(26.0).color(accent()));
                            ui.vertical(|ui| {
                                ui.label(RichText::new(tr("Mixeur est désinstallé")).font(semibold(16.0)).color(TEXT));
                                ui.label(
                                    RichText::new(if self.remove_settings {
                                        tr("Tes réglages ont été effacés.")
                                    } else {
                                        tr("Tes réglages sont gardés pour une prochaine installation.")
                                    })
                                    .size(12.5)
                                    .color(TEXT_MUTED),
                                );
                            });
                        });
                    }
                    (None, Some(Err(e))) => {
                        widgets::notice(ui, icon::WARNING_CIRCLE, DANGER, e);
                    }
                }
            });
    }
}
