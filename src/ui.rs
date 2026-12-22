//! L'interface, façon console de mixage.
//!
//!   ┌ barre du haut : moteur, latence ─────────────────────────────┐
//!   │ ENTRÉES  [Micro] [Son Windows] [+]   │ SORTIES [A1] [A2] [B1] │
//!   │ ÉGALISEUR de la tranche sélectionnée                          │
//!   └ barre d'état ─────────────────────────────────────────────────┘
//!
//! L'interface ne touche jamais l'audio : elle écrit dans `StripParams`
//! (atomiques) et lit les vumètres.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, Frame, Layout, Margin, Mesh, Pos2, Rect, RichText,
    ScrollArea, Sense, Shape, Stroke, StrokeKind, Ui, pos2, vec2,
};
use egui_phosphor::regular as icon;

use crate::lang::{self, LANGS, tr};
use crate::trf;
use crate::appeq::{AppEq, AppRule, AppState, Output};
use crate::appvol::{AppVolume, AppVolumes, DuckConfig};
use crate::config::{self, AppConfig, ChannelConfig, ChannelKind};
use crate::dsp::biquad::{BandSettings, Coeffs, FilterKind};
use crate::dsp::params::{BUS_LABELS, NB_BANDS, NB_BUSES, StripParams, default_bands};
use crate::engine::{self, ChannelSpec, DeviceInfo, DeviceList, Engine};
use crate::micmute::MicSwitch;
use crate::motion::{self, mix};
use crate::presets;
use crate::startup;
use crate::studio::{MicCtx, Studio};
use crate::system;
use crate::theme::{self, *};
use crate::tray::Tray;
use crate::update;
use crate::widgets::{self, METER_MIN_DB, format_freq, section_label};
use mixeur_dsp::shared::{ApoSettings, SharedBlock};
use mixeur_dsp::voice::VoiceSettings;

const F_MIN: f32 = 20.0;
const F_MAX: f32 = 20_000.0;
const EQ_RANGE_DB: f32 = 18.0;
const GRAPH_DB: f32 = 24.0;
const DISPLAY_SR: f32 = 48_000.0;
const STRIP_W: f32 = 132.0;
const FADER_H: f32 = 160.0;

fn kind_icon(k: ChannelKind) -> &'static str {
    match k {
        ChannelKind::Microphone => icon::MICROPHONE,
        ChannelKind::System => icon::DESKTOP,
        ChannelKind::Generic => icon::WAVEFORM,
        ChannelKind::Headphones => icon::HEADPHONES,
        ChannelKind::Speakers => icon::SPEAKER_HIGH,
        ChannelKind::Virtual => icon::PLUGS_CONNECTED,
    }
}

/// Ce que fait le moteur de routage (cpal). Il ne tourne que si on en a besoin :
/// l'APO, la soundboard et les effets n'en dépendent pas.
#[derive(Clone, PartialEq, Debug)]
enum EngineMode {
    Off,
    /// "M'entendre dans le casque" : micro par défaut → sortie par défaut.
    Monitor {
        input: Option<String>,
        output: Option<String>,
    },
    /// Routage avancé : toutes les entrées et sorties de la console.
    Console,
}

/// Où en est la mise à jour.
enum UpdateUi {
    Idle,
    /// Vérification en cours (`true` = demandée à la main : on affiche le résultat).
    Checking(
        std::thread::JoinHandle<Result<Option<update::Release>, String>>,
        bool,
    ),
    UpToDate,
    Available(update::Release),
    Downloading(
        std::thread::JoinHandle<Result<std::path::PathBuf, String>>,
        update::Release,
    ),
    /// L'installateur est lancé : il va fermer ce Mixeur et relancer le nouveau.
    Installing,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Sel {
    Input(usize),
    Bus(usize),
    System(usize),
}

/// Le rôle d'une tranche dans la console.
#[derive(Clone, Copy)]
enum Role<'a> {
    /// Entrée du moteur Mixeur (micro, câble…).
    Input,
    /// Bus de sortie du moteur Mixeur (A1, A2, B1).
    Bus(usize),
    /// Périphérique Windows traité directement par l'APO.
    System {
        device: &'a str,
        linked: bool,
        alive: bool,
        outdated: bool,
    },
}

impl Role<'_> {
    fn key(&self) -> u8 {
        match self {
            Role::Input => 0,
            Role::Bus(_) => 1,
            Role::System { .. } => 2,
        }
    }
}

/// Une tranche de la console (entrée ou bus).
struct Channel {
    name: String,
    kind: ChannelKind,
    device: Option<String>,
    params: Arc<StripParams>,
    bands: [BandSettings; NB_BANDS],
    gain_db: f32,
    muted: bool,
    eq_on: bool,
    routes: [bool; NB_BUSES],
    meter_in: [f32; 2],
    meter_out: [f32; 2],
    selected_band: usize,
    dragging: Option<usize>,
    /// Égaliseur en mode avancé (tableau des 8 bandes) plutôt que simple.
    eq_advanced: bool,
    /// Baisser le volume du point le plus haut de la courbe, pour ne jamais saturer.
    headroom: bool,
    /// Cette baisse (dB), et les bandes pour lesquelles elle a été calculée.
    trim_db: f32,
    trim_for: Option<[BandSettings; NB_BANDS]>,
}

/// Ce que l'utilisateur a fait sur une tranche pendant cette image.
#[derive(Default)]
struct StripActions {
    select: bool,
    device_changed: bool,
    remove: bool,
}

impl Channel {
    fn new(
        name: &str,
        kind: ChannelKind,
        device: Option<String>,
        routes: [bool; NB_BUSES],
    ) -> Self {
        let bands = default_bands();
        Channel {
            name: name.to_owned(),
            kind,
            device,
            params: Arc::new(StripParams::new(bands)),
            bands,
            gain_db: 0.0,
            muted: false,
            eq_on: true,
            routes,
            meter_in: [METER_MIN_DB; 2],
            meter_out: [METER_MIN_DB; 2],
            selected_band: 3,
            dragging: None,
            eq_advanced: false,
            headroom: false,
            trim_db: 0.0,
            trim_for: None,
        }
    }

    /// Met à jour la baisse anti-saturation (recalculée seulement si la courbe a changé).
    fn refresh_trim(&mut self) {
        let wanted = (self.headroom && self.eq_on).then_some(self.bands);
        if wanted != self.trim_for {
            self.trim_for = wanted;
            self.trim_db = wanted.map_or(0.0, |b| presets::peak_boost_db(&b, DISPLAY_SR));
        }
    }

    /// Le volume réellement appliqué : le fader, moins la baisse anti-saturation.
    fn output_gain_db(&self) -> f32 {
        self.gain_db - self.trim_db
    }

    fn from_config(c: &ChannelConfig) -> Self {
        let mut ch = Channel::new(&c.name, c.kind, c.device.clone(), c.routes);
        if let Ok(b) = <[BandSettings; NB_BANDS]>::try_from(c.bands.clone()) {
            ch.bands = b;
        }
        ch.gain_db = c.gain_db;
        ch.muted = c.muted;
        ch.eq_on = c.eq_on;
        ch.headroom = c.headroom;
        ch.refresh_trim();
        ch.sync_params();
        ch
    }

    fn to_config(&self) -> ChannelConfig {
        ChannelConfig {
            name: self.name.clone(),
            kind: self.kind,
            device: self.device.clone(),
            gain_db: self.gain_db,
            muted: self.muted,
            eq_on: self.eq_on,
            bands: self.bands.to_vec(),
            routes: self.routes,
            headroom: self.headroom,
        }
    }

    fn spec(&self) -> ChannelSpec {
        ChannelSpec {
            name: self.name.clone(),
            device: self.device.clone(),
            params: self.params.clone(),
        }
    }

    /// Pousse les réglages vers le thread audio (seulement ce qui a changé pour l'EQ).
    fn sync_params(&self) {
        let p = &self.params;
        for i in 0..NB_BANDS {
            if p.band(i) != self.bands[i] {
                p.set_band(i, &self.bands[i]);
            }
        }
        if p.eq_bypass.load(Ordering::Relaxed) == self.eq_on {
            p.eq_bypass.store(!self.eq_on, Ordering::Relaxed);
            p.bump_eq();
        }
        p.gain_db.store(self.output_gain_db());
        p.muted.store(self.muted, Ordering::Relaxed);
        for b in 0..NB_BUSES {
            p.routes[b].store(self.routes[b], Ordering::Relaxed);
        }
    }

    fn update_meters(&mut self, dt: f32) {
        // Les crêtes arrivent du thread audio ; on les fait retomber à ~24 dB/s.
        let fall = 24.0 * dt;
        for ch in 0..2 {
            let pin = to_db(self.params.peak_in[ch].take());
            let pout = to_db(self.params.peak_out[ch].take());
            self.meter_in[ch] = pin.max(self.meter_in[ch] - fall);
            self.meter_out[ch] = pout.max(self.meter_out[ch] - fall);
        }
    }

    // ───────────────────────── tranche de console ─────────────────────────

    fn strip(
        &mut self,
        ui: &mut Ui,
        idx: usize,
        role: Role,
        devices: &DeviceList,
        bus_names: &[String; NB_BUSES],
        selected: bool,
        can_remove: bool,
    ) -> StripActions {
        let mut act = StripActions::default();
        let salt = ("strip-dev", role.key(), idx);

        // Pas de cadre par tranche : un simple fond quand elle est sélectionnée ou survolée.
        // Le clic de fond est déclaré via le scope, donc *sous* les widgets de la tranche.
        let resp = ui
            .scope_builder(egui::UiBuilder::new().sense(Sense::click()), |ui| {
                let bg = ui.painter().add(Shape::Noop);
                let inner = ui.vertical(|ui| {
                    ui.set_width(STRIP_W);
                    ui.spacing_mut().item_spacing.y = 6.0;

                    // Nom (clic pour renommer) + suppression pour les entrées.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            RichText::new(kind_icon(self.kind))
                                .size(15.0)
                                .color(if selected { accent() } else { TEXT_MUTED }),
                        );
                        let name_w = STRIP_W - if can_remove { 44.0 } else { 26.0 };
                        ui.add(
                            egui::TextEdit::singleline(&mut self.name)
                                .font(semibold(13.5))
                                .frame(Frame::NONE)
                                .desired_width(name_w),
                        )
                        .on_hover_text(tr("Clic pour renommer"));
                        if matches!(role, Role::Input) && can_remove {
                            let r = ui.add(
                                egui::Label::new(
                                    RichText::new(icon::X).size(12.0).color(TEXT_FAINT),
                                )
                                .sense(Sense::click()),
                            );
                            if r.on_hover_text(tr("Supprimer l'entrée"))
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                act.remove = true;
                            }
                        }
                    });

                    // Périphérique, en texte discret.
                    match role {
                        Role::Input => {
                            act.device_changed =
                                device_combo(ui, salt, &devices.inputs, &mut self.device, STRIP_W);
                        }
                        Role::Bus(b) => {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.label(
                                    RichText::new(BUS_LABELS[b])
                                        .font(mono(11.0))
                                        .color(TEXT_FAINT),
                                );
                                act.device_changed = device_combo(
                                    ui,
                                    salt,
                                    &devices.outputs,
                                    &mut self.device,
                                    STRIP_W - 24.0,
                                );
                            });
                        }
                        Role::System {
                            device,
                            linked,
                            alive,
                            outdated,
                        } => system_device_box(ui, device, linked, alive, outdated, STRIP_W),
                    }

                    // Vumètres + fader, centrés.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.add_space((STRIP_W - 92.0) / 2.0);
                        widgets::meter(ui, self.meter_in, FADER_H);
                        widgets::fader(ui, &mut self.gain_db, FADER_H)
                            .on_hover_text(tr("Double-clic : 0 dB"));
                        widgets::meter(ui, self.meter_out, FADER_H);
                    });

                    // Volume : glisser ou taper la valeur.
                    ui.horizontal(|ui| {
                        ui.add_space((STRIP_W - 96.0) / 2.0);
                        widgets::num_field(
                            ui,
                            &mut self.gain_db,
                            widgets::FADER_MIN_DB..=widgets::FADER_MAX_DB,
                            0.1,
                            96.0,
                            |v| {
                                if v <= widgets::FADER_MIN_DB {
                                    "-∞ dB".into()
                                } else {
                                    format!("{v:+.1} dB")
                                }
                            },
                        );
                    });

                    // Routage (entrées) : vers quels bus envoyer.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if let Role::Input = role {
                            for b in 0..NB_BUSES {
                                let tip =
                                    trf!("Envoyer vers {} ({})", bus_names[b], BUS_LABELS[b]);
                                if widgets::route_chip(ui, BUS_LABELS[b], self.routes[b], &tip)
                                    .clicked()
                                {
                                    self.routes[b] = !self.routes[b];
                                }
                            }
                        } else {
                            ui.allocate_exact_size(vec2(1.0, 26.0), Sense::hover());
                        }
                    });

                    // Mute + EQ (allumé / coupé), petits et discrets.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let (ic, tip) = if self.muted {
                            (icon::SPEAKER_SIMPLE_SLASH, tr("Réactiver le son"))
                        } else {
                            (icon::SPEAKER_SIMPLE_HIGH, tr("Couper le son"))
                        };
                        if widgets::icon_button(ui, ic, self.muted, tip).clicked() {
                            self.muted = !self.muted;
                        }
                        let eq_tip = if self.eq_on {
                            tr("Égaliseur actif (clic pour le contourner)")
                        } else {
                            tr("Égaliseur contourné (clic pour l'activer)")
                        };
                        if widgets::soft_toggle(ui, "EQ", self.eq_on, eq_tip).clicked() {
                            self.eq_on = !self.eq_on;
                        }
                    });
                });
                // Fond de la tranche (dessiné sous son contenu).
                let r = inner.response.rect.expand2(vec2(8.0, 8.0));
                let h = motion::toward(ui, (salt, "survol"), ui.rect_contains_pointer(r));
                let s = motion::toward(ui, (salt, "choisie"), selected);
                let fill = SURFACE_2.gamma_multiply((0.5 * h).max(s));
                ui.painter().set(bg, Shape::rect_filled(r, 8.0, fill));
                if s > 0.0 {
                    // Petit trait accent en haut : "c'est l'EQ de cette tranche qui est affiché".
                    ui.painter().rect_filled(
                        Rect::from_center_size(
                            r.center_top() + vec2(0.0, 1.0),
                            vec2((r.width() - 28.0) * s, 2.0),
                        ),
                        1.0,
                        accent().gamma_multiply(s),
                    );
                }
            })
            .response;

        // Un clic dans le fond de la tranche la sélectionne (et affiche son égaliseur).
        if resp.clicked() {
            act.select = true;
        }
        act
    }

    // ───────────────────────── éditeur d'EQ ─────────────────────────

    fn eq_editor(&mut self, ui: &mut Ui, tag: Option<&str>) {
        // En-tête : titre, mode Simple / Avancé, activé.
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(kind_icon(self.kind))
                    .size(16.0)
                    .color(accent()),
            );
            ui.label(
                RichText::new(trf!("Égaliseur · {}", self.name))
                    .font(semibold(15.0))
                    .color(TEXT),
            );
            if let Some(t) = tag {
                widgets::tag(ui, t);
            }
            ui.add_space(18.0);
            let mut mode = self.eq_advanced as usize;
            if widgets::tabs(
                ui,
                &mut mode,
                &[(icon::SLIDERS, tr("Simple")), (icon::TABLE, tr("Avancé"))],
            ) {
                self.eq_advanced = mode == 1;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                widgets::switch(ui, &mut self.eq_on);
                ui.label(
                    RichText::new(if self.eq_on { tr("Activé") } else { tr("Contourné") })
                        .color(TEXT_MUTED)
                        .small(),
                );
            });
        });
        ui.add_space(12.0);

        // Préréglages : un point de départ en un clic.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            section_label(ui, tr("Préréglages"));
            ui.add_space(4.0);
            for (name, gains, cut_lows) in EQ_PRESETS {
                let preset = eq_preset(gains, cut_lows);
                if widgets::chip(ui, tr(name), self.bands == preset).clicked() {
                    self.bands = preset;
                    self.eq_on = true;
                }
            }
        });
        // Pour l'écoute seulement : sur un micro, ces courbes n'ont pas de sens.
        let listening = self.kind != ChannelKind::Microphone;
        if listening {
            ui.add_space(8.0);
            self.music_presets(ui);
        }
        ui.add_space(12.0);

        self.eq_graph(ui);
        if listening {
            ui.add_space(10.0);
            self.headroom_row(ui);
        }
        ui.add_space(16.0);
        ui.add_enabled_ui(self.eq_on, |ui| {
            ui.multiply_opacity(motion::appear(ui, "eq-mode", self.eq_advanced, 0.2));
            if self.eq_advanced {
                self.eq_table(ui);
            } else {
                self.eq_simple(ui);
            }
        });
    }

    /// Les courbes pour la musique, et ce que fait celle qui est choisie.
    fn music_presets(&mut self, ui: &mut Ui) {
        let mut active = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            section_label(ui, tr("Musique"));
            ui.add_space(4.0);
            for p in &presets::MUSIC {
                let bands = p.bands();
                let on = self.bands == bands;
                if on {
                    active = Some(tr(p.hint));
                }
                if widgets::chip(ui, tr(p.name), on).on_hover_text(tr(p.hint)).clicked() {
                    self.bands = bands;
                    self.eq_on = true;
                    self.headroom = true;
                }
            }
        });
        if let Some(hint) = active {
            ui.add_space(6.0);
            ui.label(RichText::new(hint).size(12.5).color(TEXT_MUTED));
        }
    }

    /// Interrupteur "Éviter la saturation", avec la baisse de volume appliquée.
    fn headroom_row(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            widgets::switch(ui, &mut self.headroom);
            self.refresh_trim();
            ui.label(RichText::new(tr("Éviter la saturation")).size(12.5).color(TEXT));
            let detail = if self.trim_db >= 0.05 {
                trf!("volume baissé de {} dB pour compenser la courbe", format_args!("{:.1}", self.trim_db))
            } else if self.headroom {
                tr("rien à compenser pour l'instant").into()
            } else {
                tr("baisse le volume d'autant que la courbe l'augmente").to_string()
            };
            ui.label(RichText::new(detail).size(12.5).color(TEXT_FAINT));
        });
    }

    fn eq_graph(&mut self, ui: &mut Ui) {
        let (resp, painter) =
            ui.allocate_painter(vec2(ui.available_width(), 210.0), Sense::click_and_drag());
        let frame_rect = resp.rect;
        painter.rect(
            frame_rect,
            10.0,
            SURFACE,
            Stroke::new(1.0, BORDER),
            StrokeKind::Inside,
        );
        let rect = frame_rect.shrink2(vec2(36.0, 14.0));
        let painter = painter.with_clip_rect(frame_rect.shrink(1.0));

        for f in [50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0] {
            let x = freq_to_x(f, rect);
            painter.line_segment(
                [pos2(x, frame_rect.top()), pos2(x, frame_rect.bottom())],
                Stroke::new(1.0, GRID),
            );
            let label = if f >= 1000.0 {
                format!("{}k", f / 1000.0)
            } else {
                format!("{f}")
            };
            painter.text(
                pos2(x, frame_rect.bottom() - 6.0),
                Align2::CENTER_BOTTOM,
                label,
                body(10.0),
                TEXT_FAINT,
            );
        }
        for db in [-18.0, -12.0, -6.0, 0.0, 6.0, 12.0, 18.0] {
            let y = db_to_y(db, rect);
            let color = if db == 0.0 { BORDER_STRONG } else { GRID };
            painter.line_segment(
                [pos2(rect.left() - 4.0, y), pos2(frame_rect.right(), y)],
                Stroke::new(1.0, color),
            );
            let label = if db > 0.0 {
                format!("+{db}")
            } else {
                format!("{db}")
            };
            painter.text(
                pos2(rect.left() - 10.0, y),
                Align2::RIGHT_CENTER,
                label,
                body(10.0),
                TEXT_FAINT,
            );
        }

        // Ce qui est dessiné : la courbe passe d'un réglage (ou d'une tranche) à l'autre en se
        // déformant. `weight` : une bande qu'on allume ou coupe pousse ou s'efface.
        const MORPH: f32 = 0.28;
        let shown: [BandSettings; NB_BANDS] = std::array::from_fn(|i| {
            let b = &self.bands[i];
            BandSettings {
                enabled: true,
                kind: b.kind,
                freq: motion::follow(ui, ("eq-freq", i), b.freq.max(1.0).ln(), MORPH).exp(),
                gain_db: motion::follow(ui, ("eq-gain", i), b.gain_db, MORPH),
                q: motion::follow(ui, ("eq-q", i), b.q.max(0.01).ln(), MORPH).exp(),
            }
        });
        let weight: [f32; NB_BANDS] = std::array::from_fn(|i| {
            motion::follow(ui, ("eq-bande", i), self.bands[i].enabled as u8 as f32, MORPH)
        });
        let on = motion::follow(ui, "eq-actif", self.eq_on as u8 as f32, MORPH);
        let open = motion::appear(ui, "eq-ouverture", (), 0.4);
        let coeffs: Vec<Coeffs> = shown
            .iter()
            .map(|b| Coeffs::design(b, DISPLAY_SR))
            .collect();
        let n = (rect.width() as usize / 2).max(64);
        let freqs: Vec<f32> = (0..=n)
            .map(|k| F_MIN * (F_MAX / F_MIN).powf(k as f32 / n as f32))
            .collect();
        let to_pt = |f: f32, db: f32| {
            pos2(
                freq_to_x(f, rect),
                db_to_y(db.clamp(-GRAPH_DB, GRAPH_DB), rect),
            )
        };

        let sel = &coeffs[self.selected_band];
        let sel_pts: Vec<Pos2> = freqs
            .iter()
            .map(|&f| to_pt(f, sel.magnitude_db(f, DISPLAY_SR) * open))
            .collect();
        let total: Vec<Pos2> = freqs
            .iter()
            .map(|&f| {
                let db: f32 = coeffs
                    .iter()
                    .zip(weight)
                    .filter(|(_, w)| *w > 0.0)
                    .map(|(c, w)| c.magnitude_db(f, DISPLAY_SR) * w)
                    .sum();
                to_pt(f, db * on * open)
            })
            .collect();

        painter.add(fill_to_baseline(
            &total,
            db_to_y(0.0, rect),
            accent().gamma_multiply(0.10),
        ));
        let sel_alpha = on
            * weight[self.selected_band]
            * motion::appear(ui, "eq-choisie", self.selected_band, 0.2);
        if sel_alpha > 0.0 {
            painter.line(sel_pts, Stroke::new(1.0, TEXT_MUTED.gamma_multiply(0.6 * sel_alpha)));
        }
        painter.line(
            total,
            Stroke::new(2.0, mix(TEXT_FAINT, accent(), on)),
        );

        let handle_pos = |b: &BandSettings| {
            let y = if b.kind.has_gain() { b.gain_db } else { 0.0 };
            pos2(freq_to_x(b.freq, rect), db_to_y(y, rect))
        };
        let hover_pos = resp.hover_pos();
        for (i, b) in shown.iter().enumerate() {
            let p = handle_pos(b);
            let hovered = hover_pos.is_some_and(|h| h.distance(p) < 12.0);
            let h = motion::toward(ui, ("eq-point-survol", i), hovered);
            let s = motion::toward(ui, ("eq-point-choisi", i), i == self.selected_band);
            let w = weight[i];
            let fill = mix(mix(SURFACE, SURFACE_2, w), accent(), s);
            let stroke = mix(mix(TEXT_FAINT, mix(TEXT_MUTED, TEXT, h), w), accent(), s);
            let text = mix(mix(TEXT_FAINT, TEXT, w), BG, s);
            painter.circle(p, 8.0 + s.max(h) + s, fill, Stroke::new(1.5, stroke));
            painter.text(
                p,
                Align2::CENTER_CENTER,
                (i + 1).to_string(),
                semibold(10.5),
                text,
            );
        }

        if resp.drag_started() || resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let nearest = (0..NB_BANDS)
                    .map(|i| (i, handle_pos(&self.bands[i]).distance(pos)))
                    .min_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((i, d)) = nearest {
                    if d < 16.0 {
                        self.selected_band = i;
                        self.dragging = resp.drag_started().then_some(i);
                    }
                }
            }
        }
        if resp.double_clicked() {
            self.bands[self.selected_band].gain_db = 0.0;
        }
        if let (Some(i), Some(pos)) = (self.dragging, resp.interact_pointer_pos()) {
            let b = &mut self.bands[i];
            b.freq = x_to_freq(pos.x, rect).clamp(F_MIN, F_MAX);
            if b.kind.has_gain() {
                b.gain_db =
                    (y_to_db(pos.y, rect).clamp(-EQ_RANGE_DB, EQ_RANGE_DB) * 10.0).round() / 10.0;
            }
            b.enabled = true;
        }
        if resp.drag_stopped() {
            self.dragging = None;
        }
        if resp.hovered() {
            let scroll = ui
                .ctx()
                .input_mut(|inp| std::mem::take(&mut inp.smooth_scroll_delta.y));
            if scroll != 0.0 {
                let b = &mut self.bands[self.selected_band];
                b.q = (b.q * (1.0 + scroll * 0.003)).clamp(0.1, 10.0);
            }
            if self.dragging.is_none() {
                ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
            }
        }

        if let Some(i) = self.dragging {
            let b = &self.bands[i];
            let txt = if b.kind.has_gain() {
                format!(
                    "{}   {:+.1} dB   Q {:.2}",
                    format_freq(b.freq),
                    b.gain_db,
                    b.q
                )
            } else {
                format!("{}   Q {:.2}", format_freq(b.freq), b.q)
            };
            let galley = painter.layout_no_wrap(txt, mono(11.5), TEXT);
            let anchor = handle_pos(b) + vec2(14.0, -34.0);
            let mut bubble = Rect::from_min_size(anchor, galley.size() + vec2(16.0, 10.0));
            bubble = bubble.translate(vec2(
                (frame_rect.right() - 6.0 - bubble.right()).min(0.0),
                (frame_rect.top() + 6.0 - bubble.top()).max(0.0),
            ));
            painter.rect(
                bubble,
                5.0,
                SURFACE_3,
                Stroke::new(1.0, BORDER_STRONG),
                StrokeKind::Inside,
            );
            painter.galley(bubble.min + vec2(8.0, 5.0), galley, TEXT);
        }
    }

    /// Mode simple : 6 curseurs avec des noms parlants, plus "couper les extrêmes".
    fn eq_simple(&mut self, ui: &mut Ui) {
        const SIMPLE: [(usize, &str, &str); 6] = [
            (1, "Graves", "basses, kick, grondement"),
            (2, "Bas-médiums", "rondeur, son « boueux »"),
            (3, "Médiums", "corps des voix"),
            (4, "Présence", "clarté, voix, bruits de pas"),
            (5, "Brillance", "détails, sifflantes"),
            (6, "Aigus", "air, souffle"),
        ];
        // Les 6 colonnes se partagent toute la largeur.
        let col_w = ((ui.available_width() - 5.0 * 8.0) / 6.0).clamp(128.0, 260.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            for (i, name, hint) in SIMPLE {
                ui.vertical(|ui| {
                    ui.set_width(col_w);
                    ui.spacing_mut().item_spacing.y = 4.0;
                    let b = &mut self.bands[i];
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(tr(name)).font(semibold(13.5)).color(TEXT));
                        ui.label(
                            RichText::new(format_freq(b.freq))
                                .font(mono(11.0))
                                .color(TEXT_FAINT),
                        );
                    });
                    ui.add_space(4.0);
                    let mut gain = b.gain_db;
                    let r1 = ui
                        .vertical_centered(|ui| {
                            widgets::vslider(ui, &mut gain, -12.0..=12.0, 0.0, 150.0)
                        })
                        .inner;
                    let r2 = ui
                        .horizontal(|ui| {
                            ui.add_space((col_w - 96.0) / 2.0);
                            widgets::num_field(
                                ui,
                                &mut gain,
                                -EQ_RANGE_DB..=EQ_RANGE_DB,
                                0.05,
                                96.0,
                                |v| format!("{v:+.1} dB"),
                            )
                        })
                        .inner;
                    if r1.changed() || r2.changed() {
                        b.gain_db = gain;
                        b.enabled = true;
                        self.selected_band = i;
                    }
                    if r1.drag_started() || r1.clicked() || r2.has_focus() {
                        self.selected_band = i;
                    }
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(tr(hint)).size(11.5).color(TEXT_FAINT));
                    });
                });
            }
        });
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let low = trf!("Couper les très graves (sous {})", format_freq(self.bands[0].freq));
            widgets::switch(ui, &mut self.bands[0].enabled);
            ui.label(RichText::new(low).size(12.5).color(TEXT_MUTED));
            ui.add_space(24.0);
            let high = trf!("Couper les très aigus (au-dessus de {})", format_freq(self.bands[7].freq));
            widgets::switch(ui, &mut self.bands[7].enabled);
            ui.label(RichText::new(high).size(12.5).color(TEXT_MUTED));
        });
    }

    /// Mode avancé : les 8 bandes en tableau, tout se tape au clavier.
    fn eq_table(&mut self, ui: &mut Ui) {
        egui::Grid::new(("eq-table", self.name.as_str()))
            .num_columns(7)
            .spacing([18.0, 8.0])
            .show(ui, |ui| {
                for h in [tr("Active"), tr("Bande"), tr("Type"), tr("Fréquence"), tr("Gain"), "Q", ""] {
                    section_label(ui, h);
                }
                ui.end_row();
                for i in 0..NB_BANDS {
                    let sel = i == self.selected_band;
                    let b = &mut self.bands[i];
                    let mut touched = widgets::switch(ui, &mut b.enabled).changed();

                    // Pastille numérotée (comme sur la courbe) : clic = sélectionner.
                    let (r, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let (fill, fg) = if sel {
                        (accent(), BG)
                    } else if b.enabled {
                        (SURFACE_3, TEXT)
                    } else {
                        (SURFACE_2, TEXT_FAINT)
                    };
                    ui.painter().circle_filled(r.center(), 12.0, fill);
                    ui.painter().text(
                        r.center(),
                        Align2::CENTER_CENTER,
                        (i + 1).to_string(),
                        semibold(11.5),
                        fg,
                    );
                    touched |= resp.clicked();

                    let before = b.kind;
                    egui::ComboBox::from_id_salt(("eq-kind", i))
                        .width(130.0)
                        .selected_text(tr(b.kind.label()))
                        .show_ui(ui, |ui| {
                            for k in FilterKind::ALL {
                                ui.selectable_value(&mut b.kind, k, tr(k.label()));
                            }
                        });
                    touched |= b.kind != before;

                    let speed = b.freq * 0.005;
                    let f = widgets::num_field(
                        ui,
                        &mut b.freq,
                        F_MIN..=F_MAX,
                        speed,
                        110.0,
                        format_freq,
                    );
                    let has_gain = b.kind.has_gain();
                    let g = ui
                        .add_enabled_ui(has_gain, |ui| {
                            widgets::num_field(
                                ui,
                                &mut b.gain_db,
                                -EQ_RANGE_DB..=EQ_RANGE_DB,
                                0.05,
                                96.0,
                                |v| format!("{v:+.1} dB"),
                            )
                        })
                        .inner;
                    let q = widgets::num_field(ui, &mut b.q, 0.1..=10.0, 0.01, 72.0, |v| {
                        format!("{v:.2}")
                    });
                    for r in [&f, &g, &q] {
                        touched |= r.changed() || r.has_focus() || r.drag_started();
                    }
                    if (f.changed() || g.changed() || q.changed()) && !b.enabled {
                        b.enabled = true;
                    }
                    if widgets::icon_button(
                        ui,
                        icon::ARROW_COUNTER_CLOCKWISE,
                        false,
                        tr("Remettre cette bande à zéro"),
                    )
                    .clicked()
                    {
                        *b = default_bands()[i];
                        touched = true;
                    }
                    if touched {
                        self.selected_band = i;
                    }
                    ui.end_row();
                }
            });
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                tr("Astuce : clique sur un nombre pour le taper (ex. 2.5k, -3, 0.7), ou glisse dessus. \
                 Sur la courbe : glisse un point, molette = largeur (Q), double-clic = 0 dB."),
            )
            .size(12.0)
            .color(TEXT_FAINT),
        );
    }
}

/// Préréglages d'égaliseur : gains des 8 bandes par défaut (+ coupe-bas éventuel).
const EQ_PRESETS: [(&str, [f32; NB_BANDS], bool); 7] = [
    ("Plat", [0.0; NB_BANDS], false),
    ("Basses +", [0.0, 6.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0], false),
    ("Aigus +", [0.0, 0.0, 0.0, 0.0, 1.0, 3.0, 5.0, 0.0], false),
    (
        "Voix claire",
        [0.0, -1.0, -2.0, 0.0, 3.0, 2.0, 1.0, 0.0],
        true,
    ),
    ("Chaleur", [0.0, 3.0, 2.0, 0.0, -1.0, 0.0, -2.0, 0.0], false),
    (
        "Jeu · pas",
        [0.0, -2.0, -1.0, 0.0, 4.0, 3.0, 1.0, 0.0],
        false,
    ),
    (
        "Moins de graves",
        [0.0, -6.0, -2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        true,
    ),
];

fn eq_preset(gains: [f32; NB_BANDS], cut_lows: bool) -> [BandSettings; NB_BANDS] {
    let mut b = default_bands();
    for (band, g) in b.iter_mut().zip(gains) {
        band.gain_db = g;
    }
    b[0].enabled = cut_lows;
    b
}

/// Le menu des préréglages d'une appli.
fn preset_combo(
    ui: &mut Ui,
    id: (&str, usize),
    r: &mut AppRule,
    own_curve: [BandSettings; NB_BANDS],
) {
    const OWN: &str = "Ma courbe";
    egui::ComboBox::from_id_salt(id)
        .width(190.0)
        .height(420.0)
        .selected_text(tr(&r.preset))
        .show_ui(ui, |ui| {
            let mut item = |ui: &mut Ui, name: &str, hint: &str, bands| {
                let mut resp = ui.selectable_label(r.preset == name, tr(name));
                if !hint.is_empty() {
                    resp = resp.on_hover_text(tr(hint));
                }
                if resp.clicked() {
                    r.preset = name.to_owned();
                    r.bands = bands;
                }
            };
            section_label(ui, tr("Musique"));
            for p in &presets::MUSIC {
                item(ui, p.name, p.hint, p.bands());
            }
            ui.add_space(6.0);
            section_label(ui, tr("Général"));
            for (name, gains, cut_lows) in EQ_PRESETS {
                item(ui, name, "", eq_preset(gains, cut_lows));
            }
            ui.add_space(6.0);
            section_label(ui, tr("Perso"));
            item(
                ui,
                OWN,
                tr("Copie la courbe affichée en ce moment dans l'égaliseur du périphérique."),
                own_curve,
            );
        });
}

// ═══════════════════ tranches "Windows" : pilotage de l'APO ═══════════════════

/// Un périphérique Windows traité par l'APO, piloté via la mémoire partagée.
struct SysStrip {
    guid: String,
    device_name: String,
    ch: Channel,
    link: Option<system::ApoLink>,
    /// L'APO traite du son en ce moment (son battement de cœur avance).
    alive: bool,
    last_beat: u32,
    since_beat: f32,
    retry_in: f32,
    saved: system::SavedStrip,
    /// Micro (capture) : a des effets de voix et reçoit la soundboard.
    capture: bool,
    voice: VoiceSettings,
    /// Hauteur chantée détectée par l'autotune (Hz).
    pitch: f32,
    /// Probabilité que tu parles (suppression de bruit).
    vad: f32,
    /// L'APO chargé par Windows est d'une ancienne version.
    outdated: bool,
    /// L'effet de flux est branché sur cette sortie (égaliseur par application possible).
    per_app: bool,
}

impl SysStrip {
    fn new(ep: &system::Endpoint) -> Self {
        let file = system::load_apo_settings(&ep.guid).unwrap_or_default();
        let s = file.apo;
        let kind = match ep.flow {
            system::Flow::Capture => ChannelKind::Microphone,
            _ if is_headphones(&ep.name) => ChannelKind::Headphones,
            _ => ChannelKind::Speakers,
        };
        let mut ch = Channel::new(&short_name(&ep.name), kind, None, [false; NB_BUSES]);
        ch.gain_db = file.fader_db.unwrap_or(s.gain_db);
        ch.headroom = file.headroom;
        ch.muted = s.muted;
        ch.eq_on = s.eq_on;
        ch.bands = s.bands;
        ch.refresh_trim();
        SysStrip {
            guid: ep.guid.clone(),
            device_name: ep.name.clone(),
            ch,
            link: None,
            alive: false,
            last_beat: 0,
            since_beat: f32::MAX,
            retry_in: 0.0,
            saved: file,
            capture: ep.flow == system::Flow::Capture,
            voice: s.voice,
            pitch: 0.0,
            vad: 0.0,
            outdated: false,
            per_app: ep.per_app,
        }
    }

    /// Ce que le fil de l'égaliseur par application doit savoir de cette sortie.
    fn output(&self) -> Option<Output> {
        (self.per_app && !self.capture).then(|| Output {
            guid: self.guid.clone(),
            eq_on: self.ch.eq_on,
            bands: self.ch.bands,
            fader_db: self.ch.gain_db,
            trim_db: self.ch.trim_db,
        })
    }

    /// Les réglages de la sortie, seule. (C'est aussi ce qu'on enregistre : Mixeur fermé, il
    /// n'y a plus personne pour reconnaître les applis.)
    fn settings(&self) -> ApoSettings {
        ApoSettings {
            gain_db: self.ch.output_gain_db(),
            muted: self.ch.muted,
            eq_on: self.ch.eq_on,
            bands: self.ch.bands,
            voice: self.voice,
        }
    }

    /// Une image : (re)connexion, envoi des réglages, lecture des vumètres.
    /// `in_streams` : l'EQ se fait application par application, donc pas ici.
    fn sync(&mut self, dt: f32, in_streams: bool) {
        self.ch.refresh_trim();
        self.retry_in -= dt;
        if self.link.is_none() && self.retry_in <= 0.0 {
            match system::ApoLink::open(&self.guid) {
                Ok(l) => {
                    self.link = Some(l);
                    self.outdated = false;
                }
                Err(e) => self.outdated = e == system::LinkError::Outdated,
            }
            self.retry_in = 1.0;
        }
        let Some(link) = &self.link else {
            self.alive = false;
            return;
        };
        let block = link.block();
        let mut s = self.settings();
        if in_streams {
            s.eq_on = false;
            s.gain_db = self.ch.gain_db;
        }
        block.apply(&s);
        for c in 0..2 {
            self.ch.params.peak_in[c].store_max(SharedBlock::take_peak(&block.peak_in[c]));
            self.ch.params.peak_out[c].store_max(SharedBlock::take_peak(&block.peak_out[c]));
        }
        self.pitch = f32::from_bits(block.voice_pitch.load(Ordering::Relaxed));
        self.vad = f32::from_bits(block.voice_vad.load(Ordering::Relaxed));
        let beat = block.heartbeat.load(Ordering::Relaxed);
        if beat != self.last_beat {
            self.last_beat = beat;
            self.since_beat = 0.0;
        } else {
            self.since_beat += dt;
        }
        self.alive = self.since_beat < 0.5;
    }

    /// Sauvegarde les réglages (relus par l'APO quand Windows redémarre le son).
    fn save_if_changed(&mut self) {
        let s = system::SavedStrip {
            apo: self.settings(),
            // Sans protection, le fichier reste celui d'avant (le fader = le volume appliqué).
            fader_db: self.ch.headroom.then_some(self.ch.gain_db),
            headroom: self.ch.headroom,
        };
        if s != self.saved {
            system::save_apo_settings(&self.guid, &s);
            self.saved = s;
        }
    }
}

/// Windows nomme les périphériques dans sa langue : "Casque", "Headphones", "Kopfhörer"…
fn is_headphones(name: &str) -> bool {
    let n = name.to_lowercase();
    [
        "casque", "écouteur", "headphone", "headset", "earphone", "auricular", "cascos",
        "kopfhörer", "cuffie", "auricolar", "fone", "auscultador",
    ]
    .iter()
    .any(|w| n.contains(w))
}

fn endpoint_icon(ep: &system::Endpoint) -> &'static str {
    match ep.flow {
        system::Flow::Capture => icon::MICROPHONE,
        _ if is_headphones(&ep.name) => icon::HEADPHONES,
        _ => icon::SPEAKER_HIGH,
    }
}

/// À la place du menu de périphérique : le périphérique Windows traité, et son état.
fn system_device_box(
    ui: &mut Ui,
    device: &str,
    linked: bool,
    alive: bool,
    outdated: bool,
    width: f32,
) {
    // Même hauteur que le sélecteur de périphérique des autres tranches, sans cadre.
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::hover());
    let p = ui.painter();
    let (dot, status) = match (linked, alive) {
        _ if outdated => (
            DANGER,
            tr("ancienne version chargée par Windows (Intégration Windows → Mettre à jour)"),
        ),
        (true, true) => (accent(), tr("traite le son")),
        (true, false) => (TEXT_MUTED, tr("prêt, en attente de son")),
        (false, _) => (
            DANGER,
            tr("non joignable (réactive-le dans Intégration Windows)"),
        ),
    };
    p.circle_filled(pos2(rect.left() + 9.0, rect.center().y), 3.5, dot);
    let galley = p.layout_no_wrap(
        format!("APO · {}", short_name(device)),
        body(12.5),
        TEXT_MUTED,
    );
    let clip = Rect::from_min_max(pos2(rect.left() + 18.0, rect.top()), rect.max);
    p.with_clip_rect(clip).galley(
        pos2(rect.left() + 18.0, rect.center().y - galley.size().y / 2.0),
        galley,
        TEXT_MUTED,
    );
    resp.on_hover_text(trf!("{}\nAPO Mixeur : {}", device, status));
}

// ═════════════════════════════ application ═════════════════════════════

pub struct MixerApp {
    devices: DeviceList,
    inputs: Vec<Channel>,
    buses: Vec<Channel>,
    latency_ms: f32,
    engine: Option<Engine>,
    needs_restart: bool,
    engine_mode: EngineMode,
    advanced_routing: bool,
    monitor_on: bool,
    monitor_db: f32,
    // Les deux tranches (invisibles) du retour micro.
    monitor_in: Channel,
    monitor_out: Channel,
    sel: Sel,
    last_saved: Option<AppConfig>,
    save_timer: f32,
    // Intégration Windows (APO).
    system: Vec<SysStrip>,
    show_system: bool,
    endpoints: Vec<system::Endpoint>,
    system_job: Option<std::thread::JoinHandle<anyhow::Result<u32>>>,
    system_msg: Option<(bool, String)>,
    /// La DLL compilée est plus récente que celle installée.
    update_available: bool,
    // Pages Micro et Soundboard.
    studio: Studio,
    page: usize,
    // Zone de notification et démarrage avec Windows.
    tray: Option<Tray>,
    close_to_tray: bool,
    show_settings: bool,
    autostart: bool,
    settings_error: Option<String>,
    /// Couleur d'accent (Réglages).
    accent: [u8; 3],
    /// Changement de couleur en cours : d'où elle part, et depuis quand.
    accent_fade: Option<([u8; 3], Instant)>,
    /// Langue choisie (Réglages) ; `None` = celle de Windows.
    lang: Option<String>,
    /// Premier lancement après l'installateur (`--welcome`).
    show_welcome: bool,
    /// Égaliseur par application.
    app_rules: Vec<AppRule>,
    app_eq: AppEq,
    /// Volume par application, et la musique qui baisse quand on parle.
    volumes: AppVolumes,
    duck: DuckConfig,
    /// Couper le micro d'une touche (partagé avec le fil des raccourcis).
    mic: MicSwitch,
    mic_seen: u32,
    mic_badge: bool,
    // Mises à jour.
    auto_update: bool,
    /// Partagé avec le fil qui vérifie et rappelle, même fenêtre cachée.
    watch: Arc<update::Watch>,
    update: UpdateUi,
    /// La fenêtre "Mise à jour disponible" (bouton de la barre, rappel, notification cliquée).
    show_update_popup: bool,
    /// Lancé avec --minimized : on recache la fenêtre qu'eframe montre après la 1re image.
    start_hidden: bool,
}

impl MixerApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install(&cc.egui_ctx);
        let devices = engine::list_devices();

        let loaded = config::load();
        let studio_cfg = loaded
            .as_ref()
            .map(|c| c.studio.clone())
            .unwrap_or_default();
        let close_to_tray = loaded.as_ref().is_none_or(|c| c.close_to_tray);
        let lang = loaded.as_ref().and_then(|c| c.lang.clone());
        let watch = Arc::new(update::Watch::default());
        let auto_update = loaded.as_ref().is_none_or(|c| c.auto_update);
        if let Some(c) = &loaded {
            watch.last_check.store(c.last_update_check, Ordering::Relaxed);
            watch.remind_at.store(c.update_remind_at, Ordering::Relaxed);
        }
        watch.auto.store(auto_update, Ordering::Relaxed);
        let (advanced_routing, monitor_on, monitor_db) =
            loaded.as_ref().map_or((false, false, 0.0), |c| {
                (c.advanced_routing, c.monitor_on, c.monitor_db)
            });
        let mic_badge = loaded.as_ref().is_none_or(|c| c.mic_badge);
        let mic = MicSwitch::new(mic_badge);
        let duck = loaded.as_ref().map(|c| c.duck.clone()).unwrap_or_default();
        let studio = Studio::new(&studio_cfg, &cc.egui_ctx, mic.clone());
        // La fenêtre Windows de Mixeur : l'icône la cache et la réaffiche directement.
        let hwnd = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            cc.window_handle().ok().and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            })
        };
        let tray = hwnd.and_then(|h| Tray::start(h, studio.player(), theme::accent_rgb()));
        if let Some(h) = hwnd {
            crate::titlebar::install(h);
        }
        // Le fil des mises à jour : fenêtre ouverte, c'est l'interface qui affiche le rappel
        // (sa propre fenêtre) ; cachée ou réduite, c'est une notification Windows.
        let notifier = tray.as_ref().map(Tray::notifier);
        update::spawn_watcher(watch.clone(), move |version| match &notifier {
            Some(n) if !n.main_visible() => {
                n.notify_update(version);
                true
            }
            _ => false,
        });
        let app_rules = loaded
            .as_ref()
            .map(|c| c.app_rules.clone())
            .unwrap_or_default();
        let (inputs, buses, latency_ms) = match loaded {
            Some(cfg) => (
                cfg.inputs.iter().map(Channel::from_config).collect(),
                cfg.buses.iter().map(Channel::from_config).collect(),
                cfg.latency_ms,
            ),
            None => Self::defaults(&devices),
        };

        let mut app = MixerApp {
            devices,
            inputs,
            buses,
            latency_ms,
            engine: None,
            needs_restart: false,
            engine_mode: EngineMode::Off,
            advanced_routing,
            monitor_on,
            monitor_db,
            monitor_in: Channel::new(
                tr("Retour micro"),
                ChannelKind::Microphone,
                None,
                [true, false, false],
            ),
            monitor_out: Channel::new(tr("Casque"), ChannelKind::Headphones, None, [false; NB_BUSES]),
            sel: Sel::Bus(0),
            last_saved: None,
            save_timer: 0.0,
            system: Vec::new(),
            show_system: false,
            endpoints: system::list_endpoints(),
            system_job: None,
            system_msg: None,
            update_available: system::apo_update_available(),
            studio,
            // (Debug : MIXEUR_PAGE=1 ou 2 ouvre directement une page, pour les captures d'écran.)
            page: if cfg!(debug_assertions) {
                std::env::var("MIXEUR_PAGE")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            } else {
                0
            },
            tray,
            close_to_tray,
            show_settings: false,
            autostart: startup::is_enabled(),
            settings_error: None,
            accent: theme::accent_rgb(),
            accent_fade: None,
            lang,
            show_welcome: std::env::args().any(|a| a == "--welcome"),
            app_eq: AppEq::start(app_rules.clone()),
            app_rules,
            volumes: AppVolumes::start(duck.clone()),
            duck,
            mic,
            mic_seen: 0,
            mic_badge,
            auto_update,
            watch,
            update: UpdateUi::Idle,
            show_update_popup: false,
            start_hidden: std::env::args().any(|a| a == startup::MINIMIZED_ARG),
        };
        // (Debug : MIXEUR_PAGE=6 ouvre les Réglages, pour les captures d'écran.)
        if cfg!(debug_assertions) && app.page == 6 {
            app.page = 0;
            app.show_settings = true;
        }
        app.last_saved = Some(app.to_config());
        app.refresh_system();
        if !app.system.is_empty() {
            app.sel = Sel::System(0);
        }
        app
    }

    /// Une tranche "Windows" par sortie où l'APO est installé (on garde celles déjà ouvertes).
    fn refresh_system(&mut self) {
        let mut old = std::mem::take(&mut self.system);
        // Sorties d'abord, puis micros.
        let mut eps: Vec<&system::Endpoint> =
            self.endpoints.iter().filter(|e| e.installed).collect();
        eps.sort_by_key(|e| e.flow == system::Flow::Capture);
        for ep in eps {
            match old.iter().position(|s| s.guid == ep.guid) {
                Some(i) => {
                    let mut s = old.swap_remove(i);
                    s.per_app = ep.per_app;
                    self.system.push(s);
                }
                None => self.system.push(SysStrip::new(ep)),
            }
        }
        for s in &mut old {
            s.save_if_changed();
        }
        if matches!(self.sel, Sel::System(i) if i >= self.system.len()) {
            self.sel = Sel::Bus(0);
        }
        if !self.system.iter().any(|s| s.capture) {
            self.mic.clear();
        }
    }

    /// Premier lancement : une configuration raisonnable selon les périphériques présents.
    fn defaults(d: &DeviceList) -> (Vec<Channel>, Vec<Channel>, f32) {
        let b1 = d
            .find_output("CABLE-A Input")
            .or_else(|| d.find_output("CABLE-B Input"));
        let inputs = vec![
            // Micro → B1 (le câble virtuel que Discord/OBS écoutent).
            Channel::new(
                tr("Micro"),
                ChannelKind::Microphone,
                d.default_input.clone(),
                [false, false, true],
            ),
            // Son de Windows (arrive par le câble) → casque.
            Channel::new(
                "Windows",
                ChannelKind::System,
                d.find_input("CABLE Output"),
                [true, false, false],
            ),
        ];
        let buses = vec![
            Channel::new(
                tr("Casque"),
                ChannelKind::Headphones,
                d.find_output("Casque").or(d.default_output.clone()),
                [false; 3],
            ),
            Channel::new(tr("Enceintes"), ChannelKind::Speakers, None, [false; 3]),
            Channel::new("Discord", ChannelKind::Virtual, b1, [false; 3]),
        ];
        (inputs, buses, 30.0)
    }

    fn to_config(&self) -> AppConfig {
        AppConfig {
            inputs: self.inputs.iter().map(Channel::to_config).collect(),
            buses: self.buses.iter().map(Channel::to_config).collect(),
            latency_ms: self.latency_ms,
            studio: self.studio.to_config(),
            close_to_tray: self.close_to_tray,
            advanced_routing: self.advanced_routing,
            monitor_on: self.monitor_on,
            monitor_db: self.monitor_db,
            accent: (self.accent != theme::PALETTE[0].1).then_some(self.accent),
            auto_update: self.auto_update,
            last_update_check: self.watch.last_check.load(Ordering::Relaxed),
            update_remind_at: self.watch.remind_at.load(Ordering::Relaxed),
            app_rules: self.app_rules.clone(),
            duck: self.duck.clone(),
            mic_badge: self.mic_badge,
            lang: self.lang.clone(),
        }
    }

    /// Ce que le moteur de routage doit faire maintenant.
    fn wanted_engine(&self) -> EngineMode {
        if self.advanced_routing {
            EngineMode::Console
        } else if self.monitor_on {
            EngineMode::Monitor {
                input: self.devices.default_input.clone(),
                output: self.devices.default_output.clone(),
            }
        } else {
            EngineMode::Off
        }
    }

    fn restart_engine(&mut self) {
        // On coupe d'abord l'ancien moteur : il libère les périphériques.
        self.engine = None;
        match self.engine_mode.clone() {
            EngineMode::Off => {}
            EngineMode::Console => {
                for ch in self.inputs.iter().chain(self.buses.iter()) {
                    ch.sync_params();
                }
                let inputs: Vec<ChannelSpec> = self.inputs.iter().map(Channel::spec).collect();
                let buses: Vec<ChannelSpec> = self.buses.iter().map(Channel::spec).collect();
                self.engine = Some(engine::start(&inputs, &buses, self.latency_ms));
            }
            EngineMode::Monitor { input, output } => {
                self.monitor_in.device = input;
                self.monitor_out.device = output;
                self.sync_monitor();
                self.engine = Some(engine::start(
                    &[self.monitor_in.spec()],
                    &[self.monitor_out.spec()],
                    self.latency_ms,
                ));
            }
        }
    }

    fn sync_monitor(&mut self) {
        self.monitor_in.gain_db = self.monitor_db;
        self.monitor_in.routes = [true, false, false];
        self.monitor_in.eq_on = false;
        self.monitor_out.eq_on = false;
        self.monitor_in.sync_params();
        self.monitor_out.sync_params();
    }

    /// La barre du haut, qui sert aussi de barre de titre (comme Discord) : on peut la saisir
    /// pour déplacer la fenêtre, sauf sur les onglets et les boutons.
    fn top_bar(&mut self, ui: &mut Ui) {
        let custom = crate::titlebar::active();
        let mut clickable: Vec<Rect> = Vec::new();
        ui.horizontal_centered(|ui| {
            ui.label(
                RichText::new(icon::SLIDERS_HORIZONTAL)
                    .size(18.0)
                    .color(accent()),
            );
            ui.label(RichText::new("Mixeur").font(semibold(16.0)).color(TEXT));
            ui.add_space(22.0);
            let tabs = ui.scope(|ui| {
                widgets::tabs(
                    ui,
                    &mut self.page,
                    &[
                        (icon::FADERS, tr("Console")),
                        (icon::MICROPHONE_STAGE, tr("Micro")),
                        (icon::SQUARES_FOUR, tr("Soundboard")),
                    ],
                )
            });
            clickable.push(tabs.response.rect);

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if custom {
                    let h = ui.available_height();
                    let gap = ui.spacing().item_spacing.x;
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for kind in [Caption::Close, Caption::Maximize, Caption::Minimize] {
                        let resp = caption_button(ui, kind, h);
                        clickable.push(resp.rect);
                        if resp.clicked() {
                            match kind {
                                Caption::Close => {
                                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close)
                                }
                                Caption::Maximize => crate::titlebar::toggle_maximize(),
                                Caption::Minimize => crate::titlebar::minimize(),
                            }
                        }
                    }
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.add_space(10.0);
                    if let Some(r) = self.update_button(ui) {
                        clickable.push(r);
                        ui.add_space(10.0);
                    }
                } else if let Some(r) = self.update_button(ui) {
                    clickable.push(r);
                }
                // Un sixième de tour : l'engrenage a six dents, il retombe sur lui-même.
                let gear = widgets::turning_button(
                    ui,
                    icon::GEAR_SIX,
                    self.show_settings,
                    tr("Réglages"),
                    std::f32::consts::FRAC_PI_3,
                );
                clickable.push(gear.rect);
                if gear.clicked() {
                    self.show_settings = !self.show_settings;
                    self.autostart = startup::is_enabled();
                }
                let win = widgets::icon_button(
                    ui,
                    icon::WINDOWS_LOGO,
                    self.show_system,
                    tr("Intégration Windows (APO)"),
                );
                clickable.push(win.rect);
                if win.clicked() {
                    self.show_system = !self.show_system;
                    self.endpoints = system::list_endpoints();
                }
            });
        });
        if custom {
            // Pour Windows : la barre (déplaçable) et ses zones cliquables, en pixels.
            let ppp = ui.ctx().pixels_per_point();
            let px = |r: Rect| {
                [
                    (r.min.x * ppp).floor() as i32,
                    (r.min.y * ppp).floor() as i32,
                    (r.max.x * ppp).ceil() as i32,
                    (r.max.y * ppp).ceil() as i32,
                ]
            };
            let bar = ui.max_rect();
            crate::titlebar::set_zones(
                (bar.max.y * ppp).round() as i32,
                clickable.into_iter().map(px).collect(),
            );
        }
    }

    fn status_bar(&self, ui: &mut Ui) {
        ui.horizontal_centered(|ui| {
            let apo = match self.system.len() {
                0 => tr("APO : aucun périphérique").to_string(),
                1 => tr("APO : 1 périphérique").to_string(),
                n => trf!("APO : {} périphériques", n),
            };
            let engine = match (&self.engine, &self.engine_mode) {
                (Some(e), EngineMode::Monitor { .. }) => {
                    trf!("retour micro actif · latence {} ms", format_args!("{:.0}", e.latency_ms))
                }
                (Some(e), _) => trf!("routage avancé · {} flux · latence {} ms · trous {}", e.active_streams, format_args!("{:.0}", e.latency_ms), e.status.underruns.load(Ordering::Relaxed)),
                (None, _) => tr("moteur de routage à l'arrêt (rien ne l'utilise)").into(),
            };
            ui.label(
                RichText::new(format!("{apo}   ·   {engine}"))
                    .font(mono(11.0))
                    .color(TEXT_FAINT),
            );
        });
    }

    /// Panneau "Intégration Windows" : brancher / débrancher l'APO sur un périphérique.
    fn system_window(&mut self, ctx: &egui::Context) {
        // Fin d'une installation lancée en arrière-plan (fenêtre UAC).
        if self.system_job.as_ref().is_some_and(|j| j.is_finished()) {
            let res = self.system_job.take().unwrap().join();
            self.system_msg = Some(match res {
                Ok(Ok(0)) => (
                    true,
                    tr("Terminé. Le service audio de Windows a redémarré.").into(),
                ),
                Ok(Ok(_)) => (
                    false,
                    system::install_last_log()
                        .unwrap_or_else(|| tr("Échec (voir install.log).").into()),
                ),
                Ok(Err(e)) => (false, format!("{e:#}")),
                Err(_) => (false, tr("Erreur interne.").into()),
            });
            self.endpoints = system::list_endpoints();
            self.update_available = system::apo_update_available();
            self.refresh_system();
            // Le service audio a redémarré : nos flux sont à rouvrir.
            self.devices = engine::list_devices();
            self.needs_restart = true;
        }
        // (Pas de retour anticipé si elle est fermée : egui la fait disparaître en fondu.)
        let mut open = self.show_system;
        let busy = self.system_job.is_some();
        let mut action: Option<Vec<String>> = None;

        egui::Window::new(RichText::new(tr("Intégration Windows")).font(semibold(15.0)))
            // Jamais par-dessus la barre du haut : elle sert à déplacer la fenêtre.
            .constrain_to(ctx.content_rect().with_min_y(56.0))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(560.0)
            .frame(Frame::window(&ctx.global_style()).fill(SURFACE_2).inner_margin(Margin::same(18)))
            .show(ctx, |ui| {
                ui.set_width(560.0);
                ui.label(
                    RichText::new(
                        tr("Mixeur se branche directement dans le moteur audio de Windows (APO) : \
                         le son du périphérique est traité sans détour, sans câble virtuel et \
                         sans latence ajoutée. Les effets du fabricant (Realtek, Nahimic) sont mis en \
                         pause sur ce périphérique, et restaurés à l'identique quand tu désactives."),
                    )
                    .color(TEXT_MUTED),
                );
                ui.add_space(6.0);
                widgets::notice(
                    ui,
                    icon::SLIDERS_HORIZONTAL,
                    accent(),
                    tr("Une fois activé, le périphérique apparaît dans le groupe « Windows » de la console : \
                     son EQ, son gain et son mute s'appliquent à tout le son de Windows, et restent actifs \
                     même quand Mixeur est fermé."),
                );
                ui.add_space(12.0);
                for (flow, title) in [(system::Flow::Render, tr("Sorties")), (system::Flow::Capture, tr("Micros"))] {
                section_label(ui, title);
                for ep in self.endpoints.iter().filter(|e| e.flow == flow) {
                    Frame::new()
                        .fill(SURFACE)
                        .stroke(Stroke::new(1.0, if ep.installed { accent() } else { BORDER }))
                        .corner_radius(8)
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let ic = endpoint_icon(ep);
                                ui.label(RichText::new(ic).size(17.0).color(if ep.installed { accent() } else { TEXT_MUTED }));
                                ui.label(RichText::new(&ep.name).font(semibold(13.5)).color(TEXT));
                                widgets::status_chip(ui, ep.installed);
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let (ic, label) = if ep.installed { (icon::PLUGS, tr("Désactiver")) } else { (icon::PLUGS_CONNECTED, tr("Activer")) };
                                    let r = ui.add_enabled_ui(!busy, |ui| widgets::primary_button(ui, ic, label, !ep.installed)).inner;
                                    // Réinstaller par-dessus (sans désactiver) : nouvelle DLL, mêmes réglages.
                                    if ep.installed && self.update_available {
                                        let u = ui
                                            .add_enabled_ui(!busy, |ui| widgets::primary_button(ui, icon::ARROW_COUNTER_CLOCKWISE, tr("Mettre à jour"), true))
                                            .inner
                                            .on_hover_text(tr("Installe la nouvelle version de l'APO compilée avec Mixeur."));
                                        if u.clicked() {
                                            action = Some(vec![
                                                "--apo-install".to_string(),
                                                if flow == system::Flow::Render { "Render" } else { "Capture" }.to_string(),
                                                ep.guid.clone(),
                                            ]);
                                        }
                                    }
                                    if r.clicked() {
                                        let args = vec![
                                            if ep.installed { "--apo-uninstall" } else { "--apo-install" }.to_string(),
                                            if flow == system::Flow::Render { "Render" } else { "Capture" }.to_string(),
                                            ep.guid.clone(),
                                        ];
                                        action = Some(args);
                                    }
                                });
                            });
                        });
                    ui.add_space(6.0);
                }
                ui.add_space(6.0);
                }

                ui.add_space(12.0);
                if busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new(tr("Valide la fenêtre Windows (UAC)… le son va se couper une seconde.")).color(TEXT_MUTED));
                    });
                } else if let Some((ok, msg)) = &self.system_msg {
                    let (ic, color) = if *ok { (icon::CHECK_CIRCLE, accent()) } else { (icon::WARNING_CIRCLE, DANGER) };
                    widgets::notice(ui, ic, color, msg);
                }

                ui.add_space(8.0);
                let heartbeat = system::apo_last_log().and_then(|l| {
                    let (t, _) = l.split_once(' ')?;
                    let t: u64 = t.parse().ok()?;
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
                    Some(trf!("Dernier signe de vie de l'APO : il y a {} s", now.saturating_sub(t)))
                });
                ui.label(
                    RichText::new(heartbeat.unwrap_or_else(|| tr("L'APO n'a encore jamais été chargé par Windows.").into()))
                        .font(mono(11.0))
                        .color(TEXT_FAINT),
                );
            });

        if let Some(args) = action {
            self.run_admin(args);
        }
        if busy {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        self.show_system = open;
    }

    /// Lance une opération sur l'APO (fenêtre UAC à valider).
    fn run_admin(&mut self, args: Vec<String>) {
        // L'élévation bloque jusqu'à la fin : on la fait hors de l'interface.
        self.system_msg = None;
        self.engine = None; // libère les périphériques avant le redémarrage du service audio
        self.system_job = Some(std::thread::spawn(move || system::run_elevated(&args)));
    }

    /// Un curseur par appli, et la musique qui baisse quand quelqu'un parle.
    fn volumes_card(&mut self, ui: &mut Ui) {
        let apps = self.volumes.apps();
        Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(10)
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(icon::SPEAKER_HIGH).size(16.0).color(accent()));
                    ui.label(
                        RichText::new(tr("Volume par application"))
                            .font(semibold(15.0))
                            .color(TEXT),
                    );
                });
                ui.add_space(14.0);
                if apps.is_empty() {
                    ui.label(
                        RichText::new(tr("lance une appli qui joue du son, elle apparaîtra ici"))
                            .size(12.5)
                            .color(TEXT_FAINT),
                    );
                }
                let gap = 28.0;
                let cols = ((ui.available_width() + gap) / (270.0 + gap)).floor().max(1.0);
                let w = ((ui.available_width() + gap) / cols - gap).floor();
                for row in apps.chunks(cols as usize) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for a in row {
                            ui.push_id(&a.exe, |ui| self.app_volume(ui, a, w));
                        }
                    });
                    ui.add_space(8.0);
                }
                ui.add_space(6.0);
                let y = ui.cursor().top();
                ui.painter()
                    .hline(ui.max_rect().x_range(), y, Stroke::new(1.0, BORDER));
                ui.add_space(14.0);
                self.duck_settings(ui, &apps);
            });
        ui.ctx().request_repaint_after(Duration::from_millis(500));
    }

    fn app_volume(&self, ui: &mut Ui, a: &AppVolume, w: f32) {
        ui.horizontal(|ui| {
            ui.set_width(w);
            ui.spacing_mut().item_spacing.x = 8.0;
            let (ic, tip) = if a.muted {
                (icon::SPEAKER_SIMPLE_SLASH, tr("Réactiver le son"))
            } else {
                (icon::SPEAKER_SIMPLE_HIGH, tr("Couper le son"))
            };
            if widgets::icon_button(ui, ic, a.muted, tip).clicked() {
                self.volumes.set_muted(&a.exe, !a.muted);
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut v = a.volume;
                let r = widgets::slider(
                    ui,
                    &crate::loopback::app_name(&a.exe),
                    &mut v,
                    0.0..=1.0,
                    1.0,
                    |x| {
                        if a.muted {
                            tr("coupé").into()
                        } else {
                            format!("{:.0} %", x * 100.0)
                        }
                    },
                );
                if r.changed() {
                    self.volumes.set_volume(&a.exe, v);
                }
            });
        });
    }

    fn duck_settings(&mut self, ui: &mut Ui, apps: &[AppVolume]) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width(ui.available_width() - 60.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label(
                    RichText::new(tr("Baisser la musique quand quelqu'un parle"))
                        .font(semibold(14.0))
                        .color(TEXT),
                );
                let (text, color) = if self.duck.on && self.volumes.ducking() {
                    (tr("Quelqu'un parle : la musique est baissée"), accent())
                } else {
                    (tr("Elle remonte toute seule juste après"), TEXT_MUTED)
                };
                ui.label(RichText::new(text).size(12.0).color(color));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                widgets::switch(ui, &mut self.duck.on);
            });
        });
        if !self.duck.on {
            return;
        }
        // Les applis ouvertes, plus celles déjà choisies (même fermées).
        let mut names: Vec<String> = apps.iter().map(|a| a.exe.clone()).collect();
        for e in self.duck.voice.iter().chain(&self.duck.music) {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(e)) {
                names.push(e.clone());
            }
        }
        ui.add_space(12.0);
        for (voice, label) in [(true, tr("Quand ça parle sur")), (false, tr("Baisser"))] {
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(150.0, 28.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_min_width(150.0);
                        ui.label(RichText::new(label).size(12.5).color(TEXT_MUTED));
                    },
                );
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    for exe in &names {
                        let on = if voice {
                            self.duck.is_voice(exe)
                        } else {
                            self.duck.is_music(exe)
                        };
                        let r = ui.push_id((voice, exe), |ui| {
                            widgets::chip(ui, &crate::loopback::app_name(exe), on)
                        });
                        if r.inner.clicked() {
                            self.duck.toggle(exe, voice);
                        }
                    }
                });
            });
            ui.add_space(6.0);
        }
        ui.add_space(4.0);
        ui.vertical(|ui| {
            ui.set_width(380.0);
            widgets::slider(
                ui,
                tr("Volume gardé pendant ce temps"),
                &mut self.duck.low,
                0.0..=0.9,
                0.25,
                |x| format!("{:.0} %", x * 100.0),
            );
        });
    }

    /// Les règles "appli → préréglage".
    fn app_eq_card(&mut self, ui: &mut Ui) {
        let Some(first) = self.system.iter().find(|s| !s.capture) else {
            return; // aucune sortie traitée par Mixeur
        };
        // (Debug : MIXEUR_APPEQ_DEMO montre la liste sans que l'effet soit installé.)
        let ready = self.system.iter().any(|s| s.per_app && !s.capture)
            || cfg!(debug_assertions) && std::env::var_os("MIXEUR_APPEQ_DEMO").is_some();
        let own_curve = match self.sel {
            Sel::System(i) if self.system.get(i).is_some_and(|s| !s.capture) => {
                self.system[i].ch.bands
            }
            _ => first.ch.bands,
        };
        let install = vec![
            "--apo-install".to_string(),
            "Render".to_string(),
            first.guid.clone(),
        ];
        let mut run = None;
        ui.add_space(20.0);
        Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(10)
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(icon::APP_WINDOW).size(16.0).color(accent()));
                    ui.label(
                        RichText::new(tr("Égaliseur par application"))
                            .font(semibold(15.0))
                            .color(TEXT),
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        tr("Chaque appli garde son propre réglage, même quand plusieurs jouent en même \
                         temps. Les autres suivent l'égaliseur du périphérique."),
                    )
                    .size(12.5)
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);
                if ready {
                    self.app_rules_list(ui, own_curve);
                } else if self.system_job.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(tr("Valide la fenêtre Windows (UAC)… le son va se couper une seconde."))
                                .color(TEXT_MUTED),
                        );
                    });
                } else {
                    ui.horizontal(|ui| {
                        if widgets::primary_button(ui, icon::PLUGS_CONNECTED, tr("Activer"), true).clicked() {
                            run = Some(install);
                        }
                        ui.label(
                            RichText::new(
                                tr("À faire une fois : Windows demandera ton autorisation et le son se \
                                 coupera une seconde."),
                            )
                            .size(12.5)
                            .color(TEXT_FAINT),
                        );
                    });
                    if let Some((false, msg)) = &self.system_msg {
                        ui.add_space(8.0);
                        widgets::notice(ui, icon::WARNING_CIRCLE, DANGER, msg);
                    }
                }
            });
        if let Some(args) = run {
            self.run_admin(args);
        }
    }

    fn app_rules_list(&mut self, ui: &mut Ui, own_curve: [BandSettings; NB_BANDS]) {
        let seen = self.app_eq.seen();
        let mut remove = None;
        for (i, r) in self.app_rules.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                let state = self.app_eq.state(&r.exe, &seen);
                let (dot, text) = match state {
                    AppState::Applied => (accent(), tr("réglage appliqué")),
                    AppState::Searching => (TEXT_MUTED, tr("reconnaissance du son…")),
                    AppState::Quiet => (BORDER_STRONG, tr("ne joue pas de son")),
                };
                let (d, _) = ui.allocate_exact_size(vec2(10.0, 28.0), Sense::hover());
                ui.painter().circle_filled(d.center(), 4.0, dot);
                // Colonnes fixes : les menus restent alignés d'une appli à l'autre.
                ui.allocate_ui_with_layout(vec2(190.0, 28.0), Layout::left_to_right(Align::Center), |ui| {
                    ui.set_min_width(190.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(crate::loopback::app_name(&r.exe))
                                .font(semibold(13.5))
                                .color(TEXT),
                        )
                        .truncate(),
                    )
                    .on_hover_text(format!("{}.exe", r.exe));
                });
                preset_combo(ui, ("app-preset", i), r, own_curve);
                if widgets::icon_button(ui, icon::X, false, tr("Retirer ce réglage")).clicked() {
                    remove = Some(i);
                }
                ui.add_space(6.0);
                ui.label(RichText::new(text).size(12.0).color(TEXT_FAINT));
            });
            ui.add_space(4.0);
        }
        if let Some(i) = remove {
            self.app_rules.remove(i);
        }

        // Les applis qui ont du son ouvert et pas encore de réglage : un clic pour les ajouter.
        let mut free: Vec<&str> = Vec::new();
        for a in &seen {
            let known = |e: &str| e.eq_ignore_ascii_case(&a.exe);
            if !self.app_rules.iter().any(|r| known(&r.exe)) && !free.iter().any(|e| known(e)) {
                free.push(&a.exe);
            }
        }
        if !self.app_rules.is_empty() {
            ui.add_space(8.0);
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            section_label(ui, tr("Ajouter"));
            ui.add_space(4.0);
            for exe in &free {
                if widgets::chip(ui, &format!("+  {}", crate::loopback::app_name(exe)), false)
                    .on_hover_text(format!("{exe}.exe"))
                    .clicked()
                {
                    let p = &presets::MUSIC[0];
                    self.app_rules.push(AppRule {
                        exe: exe.to_string(),
                        preset: p.name.into(),
                        bands: p.bands(),
                    });
                }
            }
            if free.is_empty() {
                ui.label(
                    RichText::new(tr("lance une appli qui joue du son, elle apparaîtra ici"))
                        .size(12.5)
                        .color(TEXT_FAINT),
                );
            }
        });
        // La liste vit toute seule (applis lancées, fermées, reconnues).
        ui.ctx().request_repaint_after(Duration::from_millis(500));
    }

    /// Lance une vérification en arrière-plan (`manual` : on affichera "à jour" ou l'erreur).
    fn start_update_check(&mut self, manual: bool) {
        if matches!(
            self.update,
            UpdateUi::Checking(..) | UpdateUi::Downloading(..) | UpdateUi::Installing
        ) {
            return;
        }
        self.update = UpdateUi::Checking(std::thread::spawn(update::check), manual);
    }

    fn start_download(&mut self, r: update::Release) {
        let rel = r.clone();
        self.update = UpdateUi::Downloading(std::thread::spawn(move || update::download(&rel)), r);
    }

    /// Fait avancer la vérification / le téléchargement, et les rappels (à chaque image).
    fn poll_update(&mut self, ctx: &egui::Context) {
        let state = std::mem::replace(&mut self.update, UpdateUi::Idle);
        self.update = match state {
            UpdateUi::Checking(job, manual) if job.is_finished() => {
                match job.join().unwrap_or_else(|_| Err(tr("erreur interne").into())) {
                    Ok(found) => {
                        self.watch
                            .last_check
                            .store(update::now_secs(), Ordering::Relaxed);
                        match found {
                            Some(r) => {
                                self.watch.set_found(Some(r.clone()));
                                UpdateUi::Available(r)
                            }
                            None if manual => UpdateUi::UpToDate,
                            None => UpdateUi::Idle,
                        }
                    }
                    Err(_) if !manual => UpdateUi::Idle,
                    Err(e) => UpdateUi::Failed(e),
                }
            }
            UpdateUi::Downloading(job, _) if job.is_finished() => {
                match job.join().unwrap_or_else(|_| Err(tr("erreur interne").into())) {
                    Ok(path) => match update::launch(&path) {
                        Ok(()) => {
                            // Sauvegarde maintenant : l'installateur va fermer ce Mixeur.
                            self.save_all();
                            UpdateUi::Installing
                        }
                        Err(e) => UpdateUi::Failed(e),
                    },
                    Err(e) => UpdateUi::Failed(e),
                }
            }
            // Le fil de surveillance a trouvé une version (vérification automatique).
            s @ (UpdateUi::Idle | UpdateUi::UpToDate) => match self.watch.found() {
                Some(r) => UpdateUi::Available(r),
                None => s,
            },
            other => other,
        };
        if matches!(
            self.update,
            UpdateUi::Checking(..) | UpdateUi::Downloading(..)
        ) {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        self.watch.auto.store(self.auto_update, Ordering::Relaxed);

        // Rappels : clic sur la notification Windows, ou l'heure du rappel est venue.
        let clicked = self.tray.as_ref().is_some_and(|t| t.take_update_click());
        if let UpdateUi::Available(_) = self.update {
            let visible = self.tray.as_ref().is_none_or(|t| t.main_visible());
            if clicked || (visible && !self.show_update_popup && self.watch.take_reminder()) {
                self.show_update_popup = true;
            }
        } else {
            self.show_update_popup = false;
        }
        // Le fil peut trouver une version à tout moment : on repasse de temps en temps.
        ctx.request_repaint_after(Duration::from_secs(30));
    }

    /// Bouton de mise à jour de la barre de titre (à gauche des boutons de Windows).
    fn update_button(&mut self, ui: &mut Ui) -> Option<Rect> {
        let (busy, tip) = match &self.update {
            UpdateUi::Available(r) => (false, trf!("Mixeur {} est disponible : clique pour l'installer", r.version)),
            UpdateUi::Downloading(_, r) => (true, trf!("Téléchargement de Mixeur {}…", r.version)),
            UpdateUi::Installing => (true, tr("Installation de la mise à jour…").to_string()),
            _ => return None,
        };
        let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
        let resp = resp.on_hover_text(tip).on_hover_cursor(CursorIcon::PointingHand);
        let p = ui.painter();
        let a = accent();
        let fill = a.gamma_multiply(0.16 + 0.14 * motion::hover(ui, &resp));
        p.rect(rect, RADIUS, fill, Stroke::new(1.0, a.gamma_multiply(0.55)), StrokeKind::Inside);
        if busy {
            egui::Spinner::new()
                .size(16.0)
                .color(a)
                .paint_at(ui, Rect::from_center_size(rect.center(), vec2(16.0, 16.0)));
        } else {
            p.text(rect.center(), Align2::CENTER_CENTER, icon::DOWNLOAD_SIMPLE, body(18.0), a);
            // Petite pastille, comme une notification.
            let dot = rect.right_top() + vec2(-5.0, 5.0);
            p.circle_filled(dot, 4.5, SURFACE);
            p.circle_filled(dot, 3.0, a);
        }
        if resp.clicked() && !busy {
            self.show_update_popup = true;
        }
        Some(rect)
    }

    /// Fenêtre "Mise à jour disponible".
    fn update_popup(&mut self, ctx: &egui::Context) {
        if !self.show_update_popup {
            return;
        }
        let UpdateUi::Available(r) = &self.update else {
            self.show_update_popup = false;
            return;
        };
        let r = r.clone();
        let mut install = false;
        let mut later = false;
        let resp = egui::Modal::new(egui::Id::NULL.with("update-popup"))
            .frame(
                Frame::window(&ctx.global_style())
                    .fill(SURFACE_2)
                    .inner_margin(Margin::same(24)),
            )
            .show(ctx, |ui| {
                ui.set_width(440.0);
                ui.horizontal(|ui| {
                    let (c, _) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                    ui.painter()
                        .circle_filled(c.center(), 22.0, accent().gamma_multiply(0.18));
                    ui.painter().text(
                        c.center(),
                        Align2::CENTER_CENTER,
                        icon::DOWNLOAD_SIMPLE,
                        body(22.0),
                        accent(),
                    );
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(tr("Mise à jour disponible"))
                                .font(semibold(18.0))
                                .color(TEXT),
                        );
                        ui.label(
                            RichText::new(trf!("Mixeur {} est prêt. Tu as la version {}.", r.version, update::current_version()))
                            .color(TEXT_MUTED),
                        );
                    });
                });
                if !r.notes.is_empty() {
                    ui.add_space(16.0);
                    Frame::new()
                        .fill(SURFACE)
                        .stroke(Stroke::new(1.0, BORDER))
                        .corner_radius(8)
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(tr("Nouveautés"))
                                    .font(semibold(12.5))
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(4.0);
                            ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                                ui.label(RichText::new(update::notes_in(&r.notes, LANGS[lang::current()].1)).size(13.0).color(TEXT));
                            });
                        });
                }
                ui.add_space(14.0);
                ui.label(
                    RichText::new(
                        tr("Tes réglages sont gardés. Mixeur se ferme quelques secondes puis se relance tout seul."),
                    )
                    .size(12.5)
                    .color(TEXT_FAINT),
                );
                ui.add_space(18.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::primary_button(ui, icon::DOWNLOAD_SIMPLE, tr("Mettre à jour"), true)
                        .clicked()
                    {
                        install = true;
                    }
                    ui.add_space(6.0);
                    if widgets::primary_button(ui, icon::CLOCK, tr("Plus tard"), false)
                        .on_hover_text(tr("On te le rappellera dans 4 heures"))
                        .clicked()
                    {
                        later = true;
                    }
                });
            });
        if resp.should_close() {
            later = true;
        }
        if install {
            self.show_update_popup = false;
            self.start_download(r);
        } else if later {
            self.show_update_popup = false;
            self.watch.remind_at.store(
                update::now_secs() + update::remind_every(),
                Ordering::Relaxed,
            );
        }
    }

    /// Bandeau d'avancement (téléchargement, installation, erreur) en haut des pages.
    fn update_banner(&mut self, ui: &mut Ui) {
        let (ic, color, text) = match &self.update {
            UpdateUi::Downloading(_, r) => (
                icon::DOWNLOAD_SIMPLE,
                accent(),
                trf!("Téléchargement de Mixeur {} et vérification de sa signature…", r.version),
            ),
            UpdateUi::Installing => (
                icon::ARROW_CIRCLE_UP,
                accent(),
                tr("Installation de la mise à jour : Mixeur va se fermer puis se relancer tout seul.").into(),
            ),
            UpdateUi::Failed(e) => (
                icon::WARNING_CIRCLE,
                DANGER,
                trf!("Mise à jour impossible : {}", e),
            ),
            _ => return,
        };
        widgets::notice(ui, ic, color, &text);
        ui.add_space(12.0);
    }

    /// Section "Mises à jour" des Réglages.
    fn update_settings(&mut self, ui: &mut Ui) {
        section_label(ui, tr("Mises à jour"));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(trf!("Version {}", update::current_version()))
                    .font(semibold(13.5))
                    .color(TEXT),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let busy = matches!(
                    self.update,
                    UpdateUi::Checking(..) | UpdateUi::Downloading(..)
                );
                if ui
                    .add_enabled_ui(!busy, |ui| {
                        widgets::primary_button(
                            ui,
                            icon::ARROWS_CLOCKWISE,
                            tr("Vérifier maintenant"),
                            false,
                        )
                    })
                    .inner
                    .clicked()
                {
                    self.start_update_check(true);
                }
                if busy {
                    ui.spinner();
                }
            });
        });
        let status = match &self.update {
            UpdateUi::UpToDate => Some((tr("Tu as la dernière version.").to_string(), TEXT_MUTED)),
            UpdateUi::Available(r) => Some((
                trf!("La version {} est disponible (bouton en haut à droite).", r.version),
                accent(),
            )),
            UpdateUi::Failed(e) => Some((e.clone(), DANGER)),
            _ => None,
        };
        if let Some((t, c)) = status {
            ui.label(RichText::new(t).size(12.5).color(c));
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            widgets::switch(ui, &mut self.auto_update);
            ui.label(
                RichText::new(tr("Vérifier automatiquement (au lancement, puis toutes les 6 heures)")).color(TEXT),
            );
        });
    }

    fn save_all(&mut self) {
        let cfg = self.to_config();
        config::save(&cfg);
        self.last_saved = Some(cfg);
        for s in &mut self.system {
            s.save_if_changed();
        }
    }

    /// La croix de la fenêtre : on cache Mixeur dans la zone de notification au lieu de quitter
    /// (sauf si on a choisi "Quitter" dans le menu de l'icône, ou désactivé l'option).
    fn handle_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        let Some(tray) = &mut self.tray else { return };
        if self.close_to_tray && !tray.quit_requested() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            tray.hide_main();
            // Caché, l'interface ne tourne plus : on sauvegarde maintenant.
            self.save_all();
        }
    }

    /// Accueil après l'installation : les trois choses à faire, en un écran.
    fn welcome_window(&mut self, ctx: &egui::Context) {
        if !self.show_welcome {
            return;
        }
        let mut picked = None;
        let mut open_system = false;
        let mut done = false;
        let resp = egui::Modal::new(egui::Id::NULL.with("welcome"))
            .frame(
                Frame::window(&ctx.global_style())
                    .fill(SURFACE_2)
                    .inner_margin(Margin::same(26)),
            )
            .show(ctx, |ui| {
                ui.set_width(520.0);
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                    let tex = ui.ctx().load_texture(
                        "welcome-logo",
                        egui::ColorImage::from_rgba_unmultiplied(
                            [88, 88],
                            &crate::logo::logo_rgba(88, self.accent),
                        ),
                        egui::TextureOptions::LINEAR,
                    );
                    ui.painter().image(
                        tex.id(),
                        r,
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    ui.vertical(|ui| {
                        ui.label(RichText::new(tr("Bienvenue dans Mixeur")).font(semibold(19.0)).color(TEXT));
                        ui.label(
                            RichText::new(tr("Égaliseur, effets de voix et soundboard, branchés directement dans Windows."))
                                .color(TEXT_MUTED),
                        );
                    });
                });
                ui.add_space(18.0);
                let step = |ui: &mut Ui, n: &str, title: &str, sub: &str| {
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 13.0, accent().gamma_multiply(0.18));
                        ui.painter().text(r.center(), Align2::CENTER_CENTER, n, semibold(12.0), accent());
                        ui.vertical(|ui| {
                            ui.label(RichText::new(title).font(semibold(14.0)).color(TEXT));
                            ui.label(RichText::new(sub).size(12.5).color(TEXT_MUTED));
                        });
                    });
                };
                step(ui, "1", tr("Branche Mixeur sur ton casque et ton micro"), tr("Une fenêtre Windows te demandera l'autorisation, puis le son se coupe une seconde."));
                ui.add_space(6.0);
                if widgets::primary_button(ui, icon::WINDOWS_LOGO, tr("Intégration Windows"), true).clicked() {
                    open_system = true;
                }
                ui.add_space(16.0);
                step(ui, "2", tr("Choisis ta couleur"), tr("Tu pourras la changer quand tu veux dans les Réglages."));
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    for (name, c) in theme::PALETTE {
                        if widgets::swatch(ui, c, self.accent == c).on_hover_text(tr(name)).clicked() {
                            picked = Some(c);
                        }
                    }
                });
                ui.add_space(16.0);
                step(ui, "3", tr("Lance-le avec Windows (conseillé)"), tr("Il démarre caché près de l'horloge : soundboard et raccourcis toujours prêts."));
                ui.add_space(6.0);
                let mut auto = self.autostart;
                ui.horizontal(|ui| {
                    if widgets::switch(ui, &mut auto).changed() {
                        let res = if auto { startup::enable() } else { startup::disable().map_err(|e| e.to_string()) };
                        self.autostart = startup::is_enabled();
                        self.settings_error = res.err();
                    }
                    ui.label(RichText::new(tr("Lancer Mixeur au démarrage de Windows")).color(TEXT));
                });
                if let Some(e) = &self.settings_error {
                    widgets::notice(ui, icon::WARNING_CIRCLE, DANGER, e);
                }
                ui.add_space(22.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::primary_button(ui, icon::CHECK, tr("C'est parti"), true).clicked() {
                        done = true;
                    }
                });
            });
        if let Some(c) = picked {
            self.apply_accent(ctx, c);
        }
        if open_system {
            self.show_system = true;
            self.endpoints = system::list_endpoints();
            self.show_welcome = false;
        }
        if done || resp.should_close() {
            self.show_welcome = false;
        }
    }

    /// Nouvelle couleur d'accent : interface, icône de la fenêtre et icône de notification.
    fn apply_accent(&mut self, ctx: &egui::Context, c: [u8; 3]) {
        self.accent = c;
        self.accent_fade = Some((theme::accent_rgb(), Instant::now()));
        ctx.request_repaint();
        ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(Arc::new(
            egui::IconData {
                rgba: crate::logo::logo_rgba(64, c),
                width: 64,
                height: 64,
            },
        ))));
        if let Some(t) = &self.tray {
            t.set_color(c);
        }
    }

    /// La nouvelle couleur se répand en douceur dans toute l'interface.
    fn fade_accent(&mut self, ctx: &egui::Context) {
        let Some((from, start)) = self.accent_fade else {
            return;
        };
        let t = if motion::enabled() {
            start.elapsed().as_secs_f32() / 0.35
        } else {
            1.0
        };
        let k = motion::ease(t);
        theme::set_accent(
            ctx,
            std::array::from_fn(|i| egui::lerp(from[i] as f32..=self.accent[i] as f32, k).round() as u8),
        );
        if t >= 1.0 {
            self.accent_fade = None;
        } else {
            ctx.request_repaint();
        }
    }

    /// Le choix de la langue. Chaque langue est écrite dans sa propre langue : on la retrouve
    /// même si on s'est trompé.
    fn language_setting(&mut self, ui: &mut Ui) {
        section_label(ui, tr("Langue"));
        ui.add_space(4.0);
        let auto = trf!("Automatique ({})", LANGS[lang::system()].1);
        let shown = match &self.lang {
            Some(code) => LANGS
                .iter()
                .find(|l| l.0 == code)
                .map_or(auto.as_str(), |l| l.1),
            None => auto.as_str(),
        };
        let mut picked = None;
        egui::ComboBox::from_id_salt("language")
            .width(220.0)
            .height(320.0)
            .selected_text(shown)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(self.lang.is_none(), auto.as_str())
                    .clicked()
                {
                    picked = Some(None);
                }
                for (code, name, _) in LANGS {
                    let on = self.lang.as_deref() == Some(code);
                    if ui.selectable_label(on, name).clicked() {
                        picked = Some(Some(code.to_string()));
                    }
                }
            });
        if let Some(l) = picked {
            lang::set(l.as_deref());
            self.lang = l;
            // "Capture de sortie · …" fait partie du nom des périphériques.
            self.devices = engine::list_devices();
            ui.ctx().request_repaint();
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        egui::Window::new(RichText::new(tr("Réglages")).font(semibold(15.0)))
            // Jamais par-dessus la barre du haut : elle sert à déplacer la fenêtre.
            .constrain_to(ctx.content_rect().with_min_y(56.0))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .frame(
                Frame::window(&ctx.global_style())
                    .fill(SURFACE_2)
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.set_width(460.0);
                self.language_setting(ui);
                ui.add_space(16.0);
                // Couleur d'accent : la palette, ou une couleur libre.
                section_label(ui, tr("Couleur de Mixeur"));
                ui.add_space(4.0);
                let mut picked = None;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    for (name, c) in theme::PALETTE {
                        if widgets::swatch(ui, c, self.accent == c).on_hover_text(tr(name)).clicked() {
                            picked = Some(c);
                        }
                    }
                    ui.add_space(6.0);
                    let mut custom = self.accent;
                    let r = egui::widgets::color_picker::color_edit_button_srgb(ui, &mut custom)
                        .on_hover_text(tr("Couleur personnalisée"));
                    if r.changed() {
                        picked = Some(custom);
                    }
                });
                if let Some(c) = picked {
                    self.apply_accent(ctx, c);
                }
                ui.add_space(16.0);
                let row = |ui: &mut Ui, title: &str, sub: &str, on: &mut bool| -> bool {
                    let mut changed = false;
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(380.0);
                            ui.label(RichText::new(title).font(semibold(13.5)).color(TEXT));
                            ui.label(RichText::new(sub).size(12.0).color(TEXT_MUTED));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            changed = widgets::switch(ui, on).changed();
                        });
                    });
                    changed
                };

                let mut auto = self.autostart;
                if row(
                    ui,
                    tr("Lancer Mixeur au démarrage de Windows"),
                    tr("Il démarre caché, dans la zone de notification : soundboard, raccourcis et \
                     son partagé sont prêts sans rien ouvrir."),
                    &mut auto,
                ) {
                    let res = if auto {
                        startup::enable()
                    } else {
                        startup::disable().map_err(|e| e.to_string())
                    };
                    self.autostart = startup::is_enabled();
                    self.settings_error = res.err().map(|e| trf!("Impossible : {}", e));
                }
                if self.autostart {
                    ui.add_space(6.0);
                    let dir = startup::install_dir()
                        .map(|d| d.display().to_string())
                        .unwrap_or_default();
                    widgets::notice(
                        ui,
                        icon::CHECK_CIRCLE,
                        accent(),
                        &trf!("Mixeur est installé dans {} : c'est cette copie qui démarre avec \
                             Windows. Elle se met à jour toute seule à chaque nouvelle version \
                             que tu lances.", dir),
                    );
                }
                ui.add_space(14.0);
                row(
                    ui,
                    tr("Fermer = garder Mixeur dans la zone de notification"),
                    tr("La croix cache la fenêtre au lieu de quitter. Pour vraiment quitter : clic \
                     droit sur l'icône → Quitter Mixeur."),
                    &mut self.close_to_tray,
                );
                if self.tray.is_none() {
                    ui.add_space(6.0);
                    widgets::notice(
                        ui,
                        icon::WARNING_CIRCLE,
                        DANGER,
                        tr("L'icône de notification n'a pas pu être créée : la croix quitte Mixeur."),
                    );
                }
                ui.add_space(16.0);
                self.update_settings(ui);
                ui.add_space(16.0);
                let r = widgets::slider(
                    ui,
                    tr("Latence du retour micro et du routage avancé"),
                    &mut self.latency_ms,
                    10.0..=200.0,
                    30.0,
                    |x| format!("{x:.0} ms"),
                );
                if r.drag_stopped() || (r.changed() && !r.dragged()) {
                    self.needs_restart = true;
                }
                ui.label(
                    RichText::new(tr("Plus bas = plus réactif, mais risque de craquements. Sans effet sur l'APO."))
                        .size(12.0)
                        .color(TEXT_FAINT),
                );
                if let Some(e) = &self.settings_error {
                    ui.add_space(6.0);
                    widgets::notice(ui, icon::WARNING_CIRCLE, DANGER, e);
                }
            });
        self.show_settings = open;
    }

    /// La DLL chargée par Windows est plus ancienne que celle de ce Mixeur.
    fn apo_update_notice(&mut self, ui: &mut Ui) {
        if self.update_available
            && let Some(s) = self.system.first()
        {
            let args = vec![
                "--apo-install".to_string(),
                if s.capture { "Capture" } else { "Render" }.to_string(),
                s.guid.clone(),
            ];
            let busy = self.system_job.is_some();
            widgets::notice(
                ui,
                icon::ARROW_COUNTER_CLOCKWISE,
                accent(),
                if busy {
                    tr("Valide la fenêtre Windows (UAC)… le son va se couper une seconde.")
                } else {
                    tr("La partie de Mixeur branchée dans Windows a une nouvelle version. Windows \
                     demandera ton autorisation et le son se coupera une seconde.")
                },
            );
            ui.add_space(6.0);
            if !busy
                && widgets::primary_button(ui, icon::ARROW_COUNTER_CLOCKWISE, tr("Mettre à jour"), true)
                    .clicked()
            {
                self.run_admin(args);
            }
            ui.add_space(10.0);
        }
    }

    fn notices(&mut self, ui: &mut Ui) {
        self.apo_update_notice(ui);
        if let Some(e) = &self.engine {
            for err in e
                .status
                .errors
                .lock()
                .map(|v| v.clone())
                .unwrap_or_default()
            {
                widgets::notice(ui, icon::WARNING_CIRCLE, DANGER, &err);
                ui.add_space(6.0);
            }
        }
        // Une entrée qui capture une sortie ET y est renvoyée : son doublé / boucle.
        let routed_inputs: &[Channel] = if self.advanced_routing {
            &self.inputs
        } else {
            &[]
        };
        for input in routed_inputs {
            let Some(dev) = &input.device else { continue };
            for (b, bus) in self.buses.iter().enumerate() {
                if input.routes[b] && bus.device.as_ref() == Some(dev) {
                    let msg = trf!("« {} » capture ce que joue « {} » et y est renvoyée : tu entends le son en double. \
                         Coupe {} sur cette entrée, ou passe par un câble virtuel.", input.name, bus.name, BUS_LABELS[b]);
                    widgets::notice(ui, icon::WARNING_CIRCLE, accent(), &msg);
                    ui.add_space(6.0);
                }
            }
        }
        // Rien n'est encore branché : le point de départ, c'est l'APO.
        if self.system.is_empty() {
            widgets::notice(
                ui,
                icon::WINDOWS_LOGO,
                accent(),
                tr("Commence par brancher Mixeur sur tes périphériques : bouton Windows en haut à droite \
                 (Intégration Windows), puis Activer sur ton casque et ton micro."),
            );
            ui.add_space(6.0);
        }
    }

    fn console(&mut self, ui: &mut Ui) {
        let bus_names: [String; NB_BUSES] = std::array::from_fn(|b| self.buses[b].name.clone());

        // Périphériques Windows traités directement par l'APO : l'essentiel.
        if !self.system.is_empty() {
            ScrollArea::horizontal()
                .id_salt("console-win")
                .show(ui, |ui| {
                    group(
                        ui,
                        "Windows",
                        tr("Traités par l'APO, même Mixeur fermé"),
                        None,
                        |ui| {
                            for i in 0..self.system.len() {
                                if i > 0 {
                                    strip_divider(ui);
                                }
                                let sel = self.sel == Sel::System(i);
                                let device = self.system[i].device_name.clone();
                                let alive = self.system[i].alive;
                                let linked = self.system[i].link.is_some();
                                let outdated = self.system[i].outdated;
                                let act = self.system[i].ch.strip(
                                    ui,
                                    i,
                                    Role::System {
                                        device: &device,
                                        linked,
                                        alive,
                                        outdated,
                                    },
                                    &self.devices,
                                    &bus_names,
                                    sel,
                                    false,
                                );
                                if act.select {
                                    self.sel = Sel::System(i);
                                }
                            }
                        },
                    );
                });
            ui.add_space(14.0);
        }

        self.routing(ui, &bus_names);
    }

    /// Routage avancé (table de mixage façon Voicemeeter) : replié et à l'arrêt par défaut.
    fn routing(&mut self, ui: &mut Ui, bus_names: &[String; NB_BUSES]) {
        Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(12)
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(icon::FLOW_ARROW).size(17.0).color(if self.advanced_routing { accent() } else { TEXT_MUTED }));
                    ui.vertical(|ui| {
                        ui.label(RichText::new(tr("Routage avancé")).font(semibold(14.0)).color(TEXT));
                        ui.label(
                            RichText::new(
                                tr("Table de mixage façon Voicemeeter : envoyer un périphérique vers un autre \
                                 (câble virtuel, double sortie…). Inutile pour l'EQ, les effets et la soundboard."),
                            )
                            .size(12.0)
                            .color(TEXT_MUTED),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        widgets::switch(ui, &mut self.advanced_routing);
                        if self.advanced_routing
                            && widgets::icon_button(ui, icon::ARROWS_CLOCKWISE, false, tr("Rafraîchir les périphériques"))
                                .clicked()
                        {
                            self.devices = engine::list_devices();
                            self.needs_restart = true;
                        }
                    });
                });
            });
        if !self.advanced_routing {
            if matches!(self.sel, Sel::Input(_) | Sel::Bus(_)) && !self.system.is_empty() {
                self.sel = Sel::System(0);
            }
            return;
        }

        ui.add_space(12.0);
        let can_remove = self.inputs.len() > 1;
        let mut remove = None;
        let mut add = false;
        ScrollArea::horizontal()
            .id_salt("console-routing")
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    group(ui, tr("Entrées"), tr("Ce que Mixeur capte"), Some(&mut add), |ui| {
                        for i in 0..self.inputs.len() {
                            if i > 0 {
                                strip_divider(ui);
                            }
                            let sel = self.sel == Sel::Input(i);
                            let act = self.inputs[i].strip(
                                ui,
                                i,
                                Role::Input,
                                &self.devices,
                                bus_names,
                                sel,
                                can_remove,
                            );
                            if act.select {
                                self.sel = Sel::Input(i);
                            }
                            if act.device_changed {
                                self.needs_restart = true;
                            }
                            if act.remove {
                                remove = Some(i);
                            }
                        }
                    });
                    group(ui, tr("Sorties"), tr("Où Mixeur envoie le son"), None, |ui| {
                        for b in 0..self.buses.len() {
                            if b > 0 {
                                strip_divider(ui);
                            }
                            let sel = self.sel == Sel::Bus(b);
                            let act = self.buses[b].strip(
                                ui,
                                b,
                                Role::Bus(b),
                                &self.devices,
                                bus_names,
                                sel,
                                false,
                            );
                            if act.select {
                                self.sel = Sel::Bus(b);
                            }
                            if act.device_changed {
                                self.needs_restart = true;
                            }
                        }
                    });
                });
            });

        if add {
            let n = self.inputs.len() + 1;
            self.inputs.push(Channel::new(
                &trf!("Entrée {}", n),
                ChannelKind::Generic,
                None,
                [true, false, false],
            ));
            self.sel = Sel::Input(self.inputs.len() - 1);
            self.needs_restart = true;
        }
        if let Some(i) = remove {
            self.inputs.remove(i);
            self.sel = Sel::Bus(0);
            self.needs_restart = true;
        }
    }
}

/// Un groupe de tranches dans un seul cadre : titre, sous-titre, bouton "+" optionnel.
fn group(
    ui: &mut Ui,
    title: &str,
    subtitle: &str,
    add: Option<&mut bool>,
    strips: impl FnOnce(&mut Ui),
) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(12)
        .inner_margin(Margin {
            left: 14,
            right: 14,
            top: 12,
            bottom: 14,
        })
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    section_label(ui, title);
                    ui.label(RichText::new(subtitle).size(11.5).color(TEXT_FAINT));
                    if let Some(add) = add {
                        ui.add_space(10.0);
                        {
                            let r = ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(trf!("{}  Entrée", icon::PLUS))
                                            .size(12.0)
                                            .color(TEXT_MUTED),
                                    )
                                    .sense(Sense::click()),
                                )
                                .on_hover_text(tr("Ajouter une entrée (micro, câble, appli…)"))
                                .on_hover_cursor(CursorIcon::PointingHand);
                            if r.clicked() {
                                *add = true;
                            }
                        }
                    }
                });
                ui.add_space(12.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    strips(ui);
                });
            });
        });
}

/// Trait vertical fin entre deux tranches d'un même groupe.
fn strip_divider(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(1.0, FADER_H + 150.0), Sense::hover());
    ui.painter().line_segment(
        [
            pos2(r.center().x, r.top() + 4.0),
            pos2(r.center().x, r.bottom() - 4.0),
        ],
        Stroke::new(1.0, BORDER),
    );
}

/// Les trois boutons de fenêtre, dessinés comme ceux de Windows 11.
#[derive(Clone, Copy, PartialEq)]
enum Caption {
    Minimize,
    Maximize,
    Close,
}

fn caption_button(ui: &mut Ui, kind: Caption, height: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(46.0, height), Sense::click());
    let tip = match kind {
        Caption::Minimize => tr("Réduire"),
        Caption::Maximize if crate::titlebar::is_maximized() => tr("Restaurer"),
        Caption::Maximize => tr("Agrandir"),
        Caption::Close => tr("Fermer"),
    };
    let resp = resp.on_hover_text(tip);
    let p = ui.painter();
    let hot = motion::hover(ui, &resp);
    let mut fg = TEXT_MUTED;
    if hot > 0.0 {
        let fill = match kind {
            Caption::Close if resp.is_pointer_button_down_on() => Color32::from_rgb(0x94, 0x1f, 0x15),
            Caption::Close => Color32::from_rgb(0xc4, 0x2b, 0x1c),
            _ if resp.is_pointer_button_down_on() => BORDER_STRONG,
            _ => SURFACE_3,
        };
        p.rect_filled(rect, 0.0, fill.gamma_multiply(hot));
        fg = mix(fg, if kind == Caption::Close { Color32::WHITE } else { TEXT }, hot);
    }
    // Glyphes de 10 px, alignés sur les pixels pour rester nets.
    let ppp = ui.ctx().pixels_per_point();
    let snap = |v: f32| (v * ppp).round() / ppp + 0.5 / ppp;
    let c = pos2(snap(rect.center().x), snap(rect.center().y));
    let s = Stroke::new(1.0, fg);
    let h = 5.0;
    match kind {
        Caption::Minimize => {
            p.line_segment([c + vec2(-h, 0.0), c + vec2(h, 0.0)], s);
        }
        Caption::Maximize if crate::titlebar::is_maximized() => {
            // Restaurer : deux carrés qui se chevauchent.
            let front = Rect::from_min_size(c + vec2(-h, -h + 2.0), vec2(8.0, 8.0));
            p.rect_stroke(front, 1.0, s, StrokeKind::Middle);
            p.line(
                vec![c + vec2(-h + 2.0, -h), c + vec2(h, -h), c + vec2(h, h - 2.0)],
                s,
            );
        }
        Caption::Maximize => {
            let r = Rect::from_center_size(c, vec2(2.0 * h, 2.0 * h));
            p.rect_stroke(r, 1.0, s, StrokeKind::Middle);
        }
        Caption::Close => {
            p.line_segment([c + vec2(-h, -h), c + vec2(h, h)], s);
            p.line_segment([c + vec2(-h, h), c + vec2(h, -h)], s);
        }
    }
    resp
}

impl eframe::App for MixerApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let dt = ui.input(|i| i.stable_dt).min(0.1);
        self.handle_close(ui.ctx());
        self.poll_update(ui.ctx());
        self.fade_accent(ui.ctx());
        if self.start_hidden && ui.ctx().cumulative_frame_nr() >= 1 {
            self.start_hidden = false;
            if let Some(t) = &self.tray {
                t.hide_quietly();
            }
        }
        // La touche "couper le micro" a servi : avant `sync`, qui renvoie notre état à l'APO.
        if let Some(muted) = self.mic.changed(&mut self.mic_seen) {
            for s in self.system.iter_mut().filter(|s| s.capture) {
                s.ch.muted = muted;
            }
        }
        for s in &mut self.system {
            s.sync(dt, self.app_eq.is_active(&s.guid));
        }
        // (Debug : une fenêtre de démonstration ne touche pas aux flux du vrai Mixeur.)
        if !(cfg!(debug_assertions) && std::env::var_os("MIXEUR_PAGE").is_some()) {
            self.app_eq
                .set_outputs(self.system.iter().filter_map(SysStrip::output).collect());
        }
        self.app_eq.set_rules(&self.app_rules);
        self.volumes.set_duck(&self.duck);
        self.mic.set_badge(self.mic_badge);
        let mic_guid = self
            .system
            .iter()
            .find(|s| s.capture)
            .map(|s| s.guid.clone());
        self.studio.tick(ui.ctx(), dt, mic_guid.as_deref());
        for ch in self
            .inputs
            .iter_mut()
            .chain(self.buses.iter_mut())
            .chain(self.system.iter_mut().map(|s| &mut s.ch))
        {
            ch.update_meters(dt);
            ch.refresh_trim();
        }

        egui::Panel::top("top")
            .exact_size(56.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .inner_margin(Margin {
                        left: 20,
                        right: 0,
                        top: 0,
                        bottom: 0,
                    })
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show(ui, |ui| self.top_bar(ui));

        egui::Panel::bottom("status")
            .exact_size(28.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .inner_margin(Margin::symmetric(20, 6))
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show(ui, |ui| self.status_bar(ui));

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(22, 18)),
            )
            .show(ui, |ui| motion::page(ui, "page", self.page, |ui| {
                self.update_banner(ui);
                let mut open_system = false;
                if self.page == 1 {
                    self.apo_update_notice(ui);
                }
                // Le micro que Windows donne aux applis, s'il échappe à Mixeur.
                let other_mic = self
                    .devices
                    .default_input
                    .as_ref()
                    .filter(|id| !self.system.iter().any(|s| s.capture && id.ends_with(&s.guid)))
                    .and_then(|id| self.devices.inputs.iter().find(|d| &d.id == id))
                    .map(|d| d.name.clone());
                let mic = self.system.iter_mut().find(|s| s.capture);
                match self.page {
                    1 => {
                        ScrollArea::vertical().id_salt("micro").show(ui, |ui| {
                            let monitor_out = self
                                .devices
                                .default_output
                                .as_ref()
                                .and_then(|id| self.devices.outputs.iter().find(|d| &d.id == id))
                                .map(|d| short_name(&d.name))
                                .unwrap_or_else(|| tr("ta sortie par défaut").into());
                            let ctx = mic.map(|m| MicCtx {
                                name: &m.ch.name,
                                voice: &mut m.voice,
                                pitch: m.pitch,
                                vad: m.vad,
                                linked: m.link.is_some(),
                                outdated: m.outdated,
                                muted: &mut m.ch.muted,
                                badge: &mut self.mic_badge,
                                other_mic,
                                monitor_on: &mut self.monitor_on,
                                monitor_db: &mut self.monitor_db,
                                monitor_out,
                            });
                            self.studio.mic_page(ui, ctx, &mut open_system);
                        });
                    }
                    2 => {
                        let has_mic = mic.is_some();
                        ScrollArea::vertical().id_salt("board").show(ui, |ui| {
                            self.studio.board_page(ui, has_mic, &mut open_system);
                        });
                    }
                    // Debug seulement (MIXEUR_PAGE=4 ou 5) : l'égaliseur seul, simple / avancé.
                    4 | 5 if cfg!(debug_assertions) => {
                        let adv = self.page == 5;
                        // MIXEUR_EQ_DEMO=n : préréglage musique n sur un bus éteint, pour ne
                        // pas toucher au vrai son pendant une capture.
                        let demo = std::env::var("MIXEUR_EQ_DEMO")
                            .ok()
                            .and_then(|v| v.parse::<usize>().ok())
                            .and_then(|n| presets::MUSIC.get(n));
                        let ch = match (self.system.first_mut(), demo) {
                            (Some(s), None) => &mut s.ch,
                            (_, demo) => {
                                let ch = &mut self.buses[0];
                                if let Some(p) = demo {
                                    ch.kind = ChannelKind::Headphones;
                                    ch.bands = p.bands();
                                    ch.headroom = true;
                                }
                                ch
                            }
                        };
                        ch.eq_advanced = adv;
                        ScrollArea::vertical().id_salt("eq-debug").show(ui, |ui| {
                            Frame::new()
                                .fill(SURFACE)
                                .stroke(Stroke::new(1.0, BORDER))
                                .corner_radius(10)
                                .inner_margin(Margin::same(16))
                                .show(ui, |ui| ch.eq_editor(ui, Some("APO")));
                        });
                    }
                    // Debug seulement (MIXEUR_PAGE=7) : l'égaliseur par application, avec des exemples.
                    7 if cfg!(debug_assertions) => {
                        if self.app_rules.is_empty() {
                            for (exe, name) in [("FortniteClient-Win64-Shipping", tr("Jeu · pas")), ("Spotify", tr("Hi-Fi"))] {
                                self.app_rules.push(AppRule {
                                    exe: exe.into(),
                                    preset: name.into(),
                                    bands: default_bands(),
                                });
                            }
                        }
                        self.app_eq_card(ui);
                    }
                    // Debug seulement (MIXEUR_PAGE=3) : la page Micro avec un faux micro, pour la mise en page.
                    3 if cfg!(debug_assertions) => {
                        let mut v = VoiceSettings {
                            tune_on: true,
                            reverb_on: true,
                            noise_on: true,
                            level_on: true,
                            ..Default::default()
                        };
                        let mut muted = false;
                        ScrollArea::vertical().id_salt("micro").show(ui, |ui| {
                            let ctx = MicCtx {
                                name: "Réseau de microphones",
                                voice: &mut v,
                                pitch: 220.0,
                                vad: 0.95,
                                linked: true,
                                outdated: false,
                                muted: &mut muted,
                                badge: &mut self.mic_badge,
                                other_mic: None,
                                monitor_on: &mut self.monitor_on,
                                monitor_db: &mut self.monitor_db,
                                monitor_out: tr("Casque").into(),
                            };
                            self.studio.mic_page(ui, Some(ctx), &mut open_system);
                        });
                    }
                    _ => {}
                }
                if open_system {
                    self.show_system = true;
                    self.endpoints = system::list_endpoints();
                }
                if self.page != 0 {
                    return;
                }
                ScrollArea::vertical().id_salt("main").show(ui, |ui| {
                    self.notices(ui);
                    self.console(ui);
                    ui.add_space(20.0);
                    self.volumes_card(ui);
                    ui.add_space(20.0);
                    let adv = self.advanced_routing;
                    let target = match self.sel {
                        Sel::Input(i) if adv && i < self.inputs.len() => {
                            Some((&mut self.inputs[i], None))
                        }
                        Sel::Bus(b) if adv && b < self.buses.len() => {
                            Some((&mut self.buses[b], Some(BUS_LABELS[b])))
                        }
                        Sel::System(i) if i < self.system.len() => {
                            Some((&mut self.system[i].ch, Some("APO")))
                        }
                        _ => None,
                    };
                    if let Some((ch, tag)) = target {
                        Frame::new()
                            .fill(SURFACE)
                            .stroke(Stroke::new(1.0, BORDER))
                            .corner_radius(10)
                            .inner_margin(Margin::same(16))
                            .show(ui, |ui| ch.eq_editor(ui, tag));
                    }
                    self.app_eq_card(ui);
                });
            }));

        self.system_window(ui.ctx());
        self.settings_window(ui.ctx());
        self.welcome_window(ui.ctx());
        self.update_popup(ui.ctx());
        // Micro coupé ou rouvert depuis un bouton : le signe à l'écran suit.
        if let Some(s) = self.system.iter().find(|s| s.capture) {
            self.mic.follow(s.ch.muted, self.mic_seen);
        }

        // Moteur de routage : lancé, changé ou coupé selon ce qui en a besoin.
        let wanted = self.wanted_engine();
        if wanted != self.engine_mode || self.needs_restart {
            self.engine_mode = wanted;
            self.needs_restart = false;
            self.restart_engine();
        }
        match self.engine_mode {
            EngineMode::Console => {
                for ch in self.inputs.iter().chain(self.buses.iter()) {
                    ch.sync_params();
                }
            }
            EngineMode::Monitor { .. } => self.sync_monitor(),
            EngineMode::Off => {}
        }
        // Avec le retour micro, la soundboard s'entend déjà par le micro : pas de doublon.
        self.studio.mic_monitor = matches!(self.engine_mode, EngineMode::Monitor { .. });

        // Sauvegarde automatique (toutes les 2 s si quelque chose a changé).
        self.save_timer += dt;
        if self.save_timer > 2.0 {
            self.save_timer = 0.0;
            let cfg = self.to_config();
            if self.last_saved.as_ref() != Some(&cfg) {
                config::save(&cfg);
                self.last_saved = Some(cfg);
            }
            for s in &mut self.system {
                s.save_if_changed();
            }
        }

        // Rafraîchissement : 30 i/s quand quelque chose bouge (vumètres, sons), presque rien
        // quand la fenêtre est cachée (eframe dessine aussi les fenêtres invisibles).
        let visible = self.tray.as_ref().is_none_or(|t| t.main_visible());
        let animating = self.engine.is_some() || !self.system.is_empty() || self.studio.animating();
        let next = if !visible {
            Duration::from_secs(2)
        } else if animating {
            Duration::from_millis(33)
        } else {
            Duration::from_millis(500)
        };
        ui.ctx().request_repaint_after(next);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        config::save(&self.to_config());
        for s in &mut self.system {
            s.save_if_changed();
        }
    }
}

fn short_name(name: &str) -> String {
    // "Casque (Realtek(R) Audio)" → "Casque" ; "Capture de sortie · Casque (…)" → "Capture · Casque"
    let base = name.split(" (").next().unwrap_or(name);
    base.replace(tr("Capture de sortie"), tr("Capture"))
}

fn device_combo(
    ui: &mut Ui,
    salt: impl std::hash::Hash + std::fmt::Debug,
    list: &[DeviceInfo],
    current: &mut Option<String>,
    width: f32,
) -> bool {
    let selected = current
        .as_ref()
        .and_then(|id| list.iter().find(|d| &d.id == id));
    let text = match selected {
        Some(d) => RichText::new(short_name(&d.name))
            .size(12.5)
            .color(TEXT_MUTED),
        None => RichText::new(tr("Choisir…")).size(12.5).color(TEXT_FAINT),
    };
    let mut changed = false;
    // Discret : pas de cadre, juste le nom et une flèche ; un fond apparaît au survol.
    let v = &mut ui.style_mut().visuals.widgets;
    v.inactive.weak_bg_fill = Color32::TRANSPARENT;
    v.inactive.bg_stroke = Stroke::NONE;
    v.hovered.weak_bg_fill = SURFACE_3;
    v.hovered.bg_stroke = Stroke::NONE;
    ui.spacing_mut().button_padding = vec2(6.0, 4.0);
    let r = egui::ComboBox::from_id_salt(salt)
        .width(width)
        .truncate()
        .selected_text(text)
        .show_ui(ui, |ui| {
            ui.spacing_mut().button_padding = vec2(10.0, 6.0);
            ui.set_min_width(300.0);
            if ui.selectable_label(current.is_none(), tr("Aucun")).clicked() {
                *current = None;
                changed = true;
            }
            for d in list {
                if ui
                    .selectable_label(current.as_deref() == Some(d.id.as_str()), &d.name)
                    .clicked()
                {
                    *current = Some(d.id.clone());
                    changed = true;
                }
            }
        });
    if let Some(d) = selected {
        r.response.on_hover_text(&d.name);
    }
    changed
}

/// Remplissage sous la courbe, jusqu'à la ligne 0 dB (des quads entre la courbe et la base).
fn fill_to_baseline(points: &[Pos2], base_y: f32, color: Color32) -> Shape {
    let mut mesh = Mesh::default();
    for w in points.windows(2) {
        let i = mesh.vertices.len() as u32;
        mesh.colored_vertex(w[0], color);
        mesh.colored_vertex(w[1], color);
        mesh.colored_vertex(pos2(w[1].x, base_y), color);
        mesh.colored_vertex(pos2(w[0].x, base_y), color);
        mesh.add_triangle(i, i + 1, i + 2);
        mesh.add_triangle(i, i + 2, i + 3);
    }
    Shape::mesh(mesh)
}

fn to_db(x: f32) -> f32 {
    if x <= 1e-6 {
        METER_MIN_DB
    } else {
        (20.0 * x.log10()).max(METER_MIN_DB)
    }
}

fn freq_to_x(f: f32, r: Rect) -> f32 {
    r.left() + (f / F_MIN).log10() / (F_MAX / F_MIN).log10() * r.width()
}

fn x_to_freq(x: f32, r: Rect) -> f32 {
    F_MIN * (F_MAX / F_MIN).powf((x - r.left()) / r.width())
}

fn db_to_y(db: f32, r: Rect) -> f32 {
    r.center().y - db / GRAPH_DB * r.height() / 2.0
}

fn y_to_db(y: f32, r: Rect) -> f32 {
    (r.center().y - y) / (r.height() / 2.0) * GRAPH_DB
}
