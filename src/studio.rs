//! Les pages "Micro" (effets de voix, son des applis envoyé dans le micro) et "Soundboard".
//!
//! L'état audio vit ailleurs : les effets de voix dans l'APO du micro (via `MicCtx`),
//! la soundboard et le partage dans `MicFeed`. Ici, on ne fait que l'interface.

use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::Instant;

use eframe::egui::{
    self, Align, Align2, CursorIcon, Frame, Layout, Margin, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, pos2, vec2,
};
use egui_phosphor::regular as icon;
use mixeur_dsp::voice::{NOTE_NAMES, SCALES, VoiceSettings};

use crate::lang::tr;
use crate::trf;
use crate::config::{SoundConfig, StudioConfig};
use crate::filepick;
use crate::hotkeys::{Action, Binding, Hotkey, Hotkeys};
use crate::loopback;
use crate::micfeed::MicFeed;
use crate::micmute::MicSwitch;
use crate::soundboard::{self, Clip, RATE};
use crate::motion::{self, mix};
use crate::theme::*;
use crate::widgets::{self, section_label};

/// Ce que la page Micro a besoin de savoir sur l'APO du micro.
pub struct MicCtx<'a> {
    pub name: &'a str,
    pub voice: &'a mut VoiceSettings,
    /// Hauteur chantée détectée par l'autotune (Hz, 0 = rien).
    pub pitch: f32,
    /// Probabilité que tu parles (suppression de bruit), 0..1.
    pub vad: f32,
    pub linked: bool,
    pub outdated: bool,
    /// Micro coupé, et signe à l'écran tant qu'il l'est.
    pub muted: &'a mut bool,
    pub badge: &'a mut bool,
    /// Le micro par défaut de Windows, si ce n'est pas un de ceux que Mixeur sait couper.
    pub other_mic: Option<String>,
    /// "M'entendre dans le casque" (retour du micro, effets compris).
    pub monitor_on: &'a mut bool,
    pub monitor_db: &'a mut f32,
    /// Sortie où on s'entend (sortie par défaut de Windows).
    pub monitor_out: String,
}

struct Sound {
    id: u64,
    name: String,
    path: PathBuf,
    volume: f32,
    clip: Option<Clip>,
    error: Option<String>,
    started: Option<Instant>,
    hotkey: Option<Hotkey>,
}

impl Sound {
    fn duration(&self) -> f32 {
        self.clip
            .as_ref()
            .map_or(0.0, |c| c.len() as f32 / RATE as f32)
    }
}

type DecodeJob = JoinHandle<Vec<(PathBuf, Result<Vec<[f32; 2]>, String>)>>;

pub struct Studio {
    feed: MicFeed,
    sounds: Vec<Sound>,
    next_id: u64,
    board_mic: f32,
    board_monitor: f32,
    share_volume: f32,
    share_mode: u32,
    share_apps: Vec<String>,
    picking: Option<JoinHandle<Vec<PathBuf>>>,
    decoding: Vec<DecodeJob>,
    level: f32,
    renaming: Option<u64>,
    hotkeys: Option<Hotkeys>,
    stop_hotkey: Option<Hotkey>,
    mic_hotkey: Option<Hotkey>,
    /// On attend une combinaison de touches pour ce raccourci.
    capturing: Option<Target>,
    /// "M'entendre dans le casque" est actif : la soundboard s'entend déjà par le micro,
    /// on coupe sa copie directe dans le casque (sinon elle sonnerait en double).
    pub mic_monitor: bool,
}

/// À quoi on assigne un raccourci.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    Sound(u64),
    StopAll,
    Mic,
}

fn decode_job(paths: Vec<PathBuf>) -> DecodeJob {
    std::thread::spawn(move || {
        paths
            .into_iter()
            .map(|p| {
                let r = soundboard::decode(&p).map_err(|e| format!("{e:#}"));
                (p, r)
            })
            .collect()
    })
}

fn display_name(path: &std::path::Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().replace(['_', '-'], " "))
        .unwrap_or_else(|| tr("Son").into())
}

impl Studio {
    pub fn new(cfg: &StudioConfig, ctx: &egui::Context, mic: MicSwitch) -> Studio {
        let feed = MicFeed::new(cfg.board_mic, cfg.board_monitor, cfg.share_volume);
        let hotkeys = Hotkeys::start(ctx.clone(), feed.player.clone(), mic);
        let mut s = Studio {
            feed,
            sounds: Vec::new(),
            next_id: 1,
            board_mic: cfg.board_mic,
            board_monitor: cfg.board_monitor,
            share_volume: cfg.share_volume,
            share_mode: cfg.share_mode.min(2),
            share_apps: cfg.share_apps.clone(),
            picking: None,
            decoding: Vec::new(),
            level: 0.0,
            renaming: None,
            hotkeys,
            stop_hotkey: cfg.stop_hotkey,
            mic_hotkey: cfg.mic_hotkey,
            capturing: None,
            mic_monitor: false,
        };
        for sc in &cfg.sounds {
            s.push_sound(PathBuf::from(&sc.path), Some(sc.name.clone()), sc.volume);
            if let Some(last) = s.sounds.last_mut() {
                last.hotkey = sc.hotkey;
            }
        }
        let paths: Vec<PathBuf> = s.sounds.iter().map(|x| x.path.clone()).collect();
        if !paths.is_empty() {
            s.decoding.push(decode_job(paths));
        }
        s
    }

    pub fn to_config(&self) -> StudioConfig {
        StudioConfig {
            sounds: self
                .sounds
                .iter()
                .map(|s| SoundConfig {
                    name: s.name.clone(),
                    path: s.path.to_string_lossy().into_owned(),
                    volume: s.volume,
                    hotkey: s.hotkey,
                })
                .collect(),
            board_mic: self.board_mic,
            board_monitor: self.board_monitor,
            share_volume: self.share_volume,
            share_mode: self.share_mode,
            share_apps: self.share_apps.clone(),
            stop_hotkey: self.stop_hotkey,
            mic_hotkey: self.mic_hotkey,
        }
    }

    fn push_sound(&mut self, path: PathBuf, name: Option<String>, volume: f32) -> bool {
        if self.sounds.iter().any(|s| s.path == path) {
            return false;
        }
        self.sounds.push(Sound {
            id: self.next_id,
            name: name.unwrap_or_else(|| display_name(&path)),
            path,
            volume,
            clip: None,
            error: None,
            started: None,
            hotkey: None,
        });
        self.next_id += 1;
        true
    }

    fn add_files(&mut self, paths: Vec<PathBuf>) {
        let new: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| self.push_sound(p.clone(), None, 1.0))
            .collect();
        if !new.is_empty() {
            self.decoding.push(decode_job(new));
        }
    }

    fn play(&mut self, i: usize) {
        let s = &mut self.sounds[i];
        let Some(clip) = s.clip.clone() else { return };
        self.feed.player.play(s.id, &clip, s.volume);
        s.started = Some(Instant::now());
    }

    fn stop_all(&mut self) {
        self.feed.player.stop_all();
        for s in &mut self.sounds {
            s.started = None;
        }
    }

    /// À chaque image : micro cible, chargements, applis partagées, raccourcis 1-9.
    pub fn tick(&mut self, ctx: &egui::Context, dt: f32, mic_guid: Option<&str>) {
        self.feed.set_target(mic_guid.map(str::to_owned));
        self.feed.shared.sb_mic.store(self.board_mic);
        let monitor = if self.mic_monitor {
            0.0
        } else {
            self.board_monitor
        };
        self.feed.shared.sb_monitor.store(monitor);
        self.feed.shared.share.store(self.share_volume);

        if self.picking.as_ref().is_some_and(|j| j.is_finished()) {
            let paths = self.picking.take().unwrap().join().unwrap_or_default();
            self.add_files(paths);
        }
        let mut i = 0;
        while i < self.decoding.len() {
            if self.decoding[i].is_finished() {
                let job = self.decoding.swap_remove(i);
                for (path, res) in job.join().unwrap_or_default() {
                    if let Some(s) = self.sounds.iter_mut().find(|s| s.path == path) {
                        match res {
                            Ok(v) => s.clip = Some(soundboard::to_clip(v)),
                            Err(e) => s.error = Some(e),
                        }
                    }
                }
            } else {
                i += 1;
            }
        }

        // Fichiers glissés sur la fenêtre.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| filepick::is_audio(p))
                .collect()
        });
        if !dropped.is_empty() {
            self.add_files(dropped);
        }

        self.hotkeys_tick(ctx);

        // Fin de lecture (pour l'affichage).
        for s in &mut self.sounds {
            if let Some(t) = s.started
                && t.elapsed().as_secs_f32() > s.duration()
            {
                s.started = None;
            }
        }

        // Applis partagées : c'est le thread "share" de MicFeed qui suit les applis lancées.
        self.feed.set_share(self.share_mode, &self.share_apps);

        let peak = self.feed.shared.level.take();
        self.level = peak.max(self.level * (-dt / 0.3).exp());
    }

    // ───────────────────────── raccourcis globaux ─────────────────────────

    fn hotkeys_tick(&mut self, ctx: &egui::Context) {
        // Sons lancés depuis le clavier : le thread des raccourcis les a déjà joués,
        // il ne reste qu'à l'afficher.
        if let Some(h) = &self.hotkeys {
            while let Ok(a) = h.fired.try_recv() {
                match a {
                    Action::Play { sound, .. } => {
                        if let Some(s) = self.sounds.iter_mut().find(|s| s.id == sound) {
                            s.started = Some(Instant::now());
                        }
                    }
                    Action::StopAll => {
                        for s in &mut self.sounds {
                            s.started = None;
                        }
                    }
                    // L'interface lit l'état du micro à chaque image (`MicSwitch::changed`).
                    Action::ToggleMic => {}
                }
            }
        }

        // Saisie d'une combinaison (Échap annule).
        if let Some(target) = self.capturing {
            let mut got = None;
            let mut cancel = false;
            ctx.input(|i| {
                for e in &i.events {
                    if let egui::Event::Key {
                        key,
                        physical_key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    } = e
                    {
                        if *key == egui::Key::Escape {
                            cancel = true;
                        } else if let Some(hk) = Hotkey::from_event(*key, *physical_key, *modifiers)
                        {
                            got = Some(hk);
                        }
                    }
                }
            });
            if cancel {
                self.capturing = None;
            } else if let Some(hk) = got {
                self.assign(target, Some(hk));
                self.capturing = None;
            }
        }

        // Pendant une saisie, aucun raccourci actif : la touche doit arriver jusqu'à Mixeur.
        let mut list = Vec::new();
        if self.capturing.is_none() {
            for s in &self.sounds {
                if let (Some(hk), Some(clip)) = (s.hotkey, &s.clip) {
                    list.push(Binding {
                        hotkey: hk,
                        action: Action::Play {
                            sound: s.id,
                            clip: clip.clone(),
                            volume: s.volume,
                        },
                    });
                }
            }
            if let Some(hk) = self.stop_hotkey {
                list.push(Binding {
                    hotkey: hk,
                    action: Action::StopAll,
                });
            }
            if let Some(hk) = self.mic_hotkey {
                list.push(Binding {
                    hotkey: hk,
                    action: Action::ToggleMic,
                });
            }
        }
        if let Some(h) = &mut self.hotkeys {
            h.set(list);
        }
    }

    /// Une combinaison ne sert qu'à une seule chose : on la retire d'ailleurs avant.
    fn assign(&mut self, target: Target, hk: Option<Hotkey>) {
        if let Some(k) = hk {
            for s in &mut self.sounds {
                if s.hotkey == Some(k) {
                    s.hotkey = None;
                }
            }
            for other in [&mut self.stop_hotkey, &mut self.mic_hotkey] {
                if *other == Some(k) {
                    *other = None;
                }
            }
        }
        match target {
            Target::Sound(id) => {
                if let Some(s) = self.sounds.iter_mut().find(|s| s.id == id) {
                    s.hotkey = hk;
                }
            }
            Target::StopAll => self.stop_hotkey = hk,
            Target::Mic => self.mic_hotkey = hk,
        }
    }

    /// Ctrl+Maj+1…9 pour les 9 premiers sons qui n'ont pas encore de raccourci.
    fn auto_hotkeys(&mut self) {
        for i in 0..self.sounds.len().min(9) {
            let hk = Hotkey::ctrl_shift(0x31 + i as u32);
            let used = self.sounds.iter().any(|s| s.hotkey == Some(hk))
                || [self.stop_hotkey, self.mic_hotkey].contains(&Some(hk));
            if self.sounds[i].hotkey.is_none() && !used {
                self.sounds[i].hotkey = Some(hk);
            }
        }
        if self.stop_hotkey.is_none() {
            let hk = Hotkey::ctrl_shift(0x30);
            if self.mic_hotkey != Some(hk) && !self.sounds.iter().any(|s| s.hotkey == Some(hk)) {
                self.stop_hotkey = Some(hk);
            }
        }
    }

    fn failed_hotkeys(&self) -> Vec<Hotkey> {
        self.hotkeys
            .as_ref()
            .map(|h| h.failed())
            .unwrap_or_default()
    }

    /// Fenêtre "appuie sur une combinaison".
    fn capture_modal(&mut self, ctx: &egui::Context) {
        let Some(target) = self.capturing else { return };
        let what = match target {
            Target::StopAll => tr("Tout arrêter").to_string(),
            Target::Mic => tr("Couper le micro").to_string(),
            Target::Sound(id) => self
                .sounds
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.name.clone())
                .unwrap_or_default(),
        };
        let resp = egui::Modal::new(egui::Id::NULL.with("hotkey-capture"))
            .frame(
                Frame::window(&ctx.global_style())
                    .fill(SURFACE_2)
                    .inner_margin(Margin::same(22)),
            )
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(icon::KEYBOARD).size(34.0).color(accent()));
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(trf!("Raccourci pour « {} »", what))
                            .font(semibold(15.0))
                            .color(TEXT),
                    );
                    ui.add_space(4.0);
                    ui.label(RichText::new(tr("Appuie sur la combinaison voulue")).color(TEXT_MUTED));
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(
                            tr("Exemples : Ctrl+Maj+1, Alt+F5, ou F13…F24 seules (touches macro).\n\
                             Évite Ctrl+Alt : sur un clavier AZERTY c'est AltGr (@, #, {…).\n\
                             Échap pour annuler."),
                        )
                        .size(12.0)
                        .color(TEXT_FAINT),
                    );
                    ui.add_space(12.0);
                    if widgets::primary_button(ui, icon::X, tr("Annuler"), false).clicked() {
                        self.capturing = None;
                    }
                });
            });
        if resp.should_close() {
            self.capturing = None;
        }
    }

    /// Pour l'icône de notification ("Arrêter les sons").
    pub fn player(&self) -> crate::micfeed::PlayHandle {
        self.feed.player.clone()
    }

    /// Quelque chose bouge à l'écran (sons en cours, vumètre du partage, chargements).
    pub fn animating(&self) -> bool {
        self.sounds.iter().any(|s| s.started.is_some())
            || self.share_mode != 0
            || self.picking.is_some()
            || !self.decoding.is_empty()
    }

    pub fn listening(&self) -> bool {
        self.feed
            .shared
            .listening
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    // ═══════════════════════════ page Micro ═══════════════════════════

    pub fn mic_page(&mut self, ui: &mut Ui, mic: Option<MicCtx>, open_system: &mut bool) {
        let Some(mic) = mic else {
            no_mic_notice(ui, open_system);
            return;
        };
        if mic.outdated {
            widgets::notice(
                ui,
                icon::WARNING_CIRCLE,
                DANGER,
                tr("L'APO chargé par Windows date d'une ancienne version de Mixeur. Ouvre Intégration \
                 Windows et clique « Mettre à jour » pour profiter des effets de voix."),
            );
            ui.add_space(10.0);
        }

        // En-tête : micro, état, préréglages.
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::MICROPHONE_STAGE).size(20.0).color(accent()));
                ui.vertical(|ui| {
                    ui.label(RichText::new(tr("Effets de voix")).font(semibold(16.0)).color(TEXT));
                    ui.label(
                        RichText::new(trf!("{} · appliqués dans toutes les applis (Discord, OBS, jeux…), même Mixeur fermé", mic.name))
                        .size(12.5)
                        .color(TEXT_MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let listening = self.listening();
                    listening_chip(ui, mic.linked, listening);
                });
            });
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                section_label(ui, tr("Préréglages"));
                ui.add_space(4.0);
                for (name, preset) in presets() {
                    // Les préréglages ne touchent pas au nettoyage de la voix.
                    let preset = VoiceSettings {
                        noise_on: mic.voice.noise_on,
                        noise_strength: mic.voice.noise_strength,
                        level_on: mic.voice.level_on,
                        level_amount: mic.voice.level_amount,
                        ..preset
                    };
                    let on = *mic.voice == preset;
                    if widgets::chip(ui, name, on).clicked() {
                        *mic.voice = preset;
                    }
                }
            });
        });
        ui.add_space(14.0);

        self.mute_card(ui, mic.muted, mic.badge, mic.other_mic.as_deref());
        ui.add_space(14.0);
        monitor_card(ui, mic.monitor_on, mic.monitor_db, &mic.monitor_out);
        ui.add_space(14.0);
        let v = mic.voice;
        let pitch = mic.pitch;
        noise_card(ui, v, mic.vad);
        ui.add_space(14.0);
        level_card(ui, v);
        ui.add_space(14.0);
        // Grille régulière : 4 colonnes (2 si la fenêtre est étroite), 8 cartes identiques.
        let gap = 12.0;
        let cols = if ui.available_width() >= 1100.0 { 4 } else { 2 };
        let card_w = ((ui.available_width() - gap * (cols - 1) as f32) / cols as f32).floor();
        for row in 0..FX_SLOTS / cols {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for c in 0..cols {
                    fx_slot(ui, row * cols + c, card_w, v, pitch);
                }
            });
            ui.add_space(gap);
        }

        ui.add_space(2.0);
        self.share_card(ui);
        self.capture_modal(&ui.ctx().clone());
    }

    /// "Couper le micro" : le bouton, sa touche, et le signe à l'écran.
    fn mute_card(&mut self, ui: &mut Ui, muted: &mut bool, badge: &mut bool, other: Option<&str>) {
        let off = motion::toward(ui, "mic-off", *muted);
        let failed = self.failed_hotkeys();
        Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, mix(BORDER, DANGER.gamma_multiply(0.7), off)))
            .corner_radius(10)
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                    ui.painter()
                        .rect_filled(r, 9.0, mix(SURFACE_3, DANGER.gamma_multiply(0.16), off));
                    let ic = if *muted { icon::MICROPHONE_SLASH } else { icon::MICROPHONE };
                    let fg = mix(TEXT_MUTED, DANGER, off);
                    ui.painter()
                        .text(r.center(), Align2::CENTER_CENTER, ic, body(18.0), fg);
                    ui.add_space(2.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            RichText::new(tr("Couper le micro")).font(semibold(14.0)).color(TEXT),
                        );
                        ui.label(
                            RichText::new(tr("Une touche suffit, même en jeu. Ta soundboard et la musique partagée continuent."))
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (ic, label) = if *muted {
                            (icon::MICROPHONE, tr("Rouvrir"))
                        } else {
                            (icon::MICROPHONE_SLASH, tr("Couper"))
                        };
                        if widgets::primary_button(ui, ic, label, *muted).clicked() {
                            *muted = !*muted;
                        }
                        ui.add_space(8.0);
                        let label = self
                            .mic_hotkey
                            .map_or(tr("Choisir une touche…").to_string(), |h| h.label());
                        let r = widgets::chip(ui, &label, self.mic_hotkey.is_some())
                            .on_hover_text(tr("Clic pour changer la touche, clic droit pour la retirer"));
                        if r.clicked() {
                            self.capturing = Some(Target::Mic);
                        }
                        if r.secondary_clicked() {
                            self.mic_hotkey = None;
                        }
                    });
                });
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    widgets::switch(ui, badge);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(tr("Garder un petit signe en haut de l'écran tant que le micro est coupé"))
                            .size(12.5)
                            .color(TEXT_MUTED),
                    );
                });
                if self.mic_hotkey.is_some_and(|h| failed.contains(&h)) {
                    ui.add_space(8.0);
                    widgets::notice(
                        ui,
                        icon::WARNING_CIRCLE,
                        DANGER,
                        tr("Cette touche est déjà utilisée par une autre appli : choisis-en une autre."),
                    );
                }
                if let Some(name) = other {
                    ui.add_space(8.0);
                    widgets::notice(
                        ui,
                        icon::WARNING_CIRCLE,
                        DANGER,
                        &trf!("Windows utilise « {} » par défaut, et Mixeur n'est pas branché dessus : la touche ne coupe pas ce micro-là. Active-le dans Intégration Windows.", name),
                    );
                }
            });
    }

    fn share_card(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(icon::SHARE_NETWORK)
                        .size(18.0)
                        .color(accent()),
                );
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(tr("Envoyer le son de tes applis dans le micro"))
                            .font(semibold(14.5))
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new(
                            tr("Fais écouter ta musique ou ton jeu à tes potes, mélangé à ta voix."),
                        )
                        .size(12.5)
                        .color(TEXT_MUTED),
                    );
                });
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (k, label) in [tr("Coupé"), tr("Applis choisies"), tr("Tout le PC")]
                    .iter()
                    .enumerate()
                {
                    if widgets::chip(ui, label, self.share_mode == k as u32).clicked() {
                        self.share_mode = k as u32;
                    }
                }
                ui.add_space(16.0);
                ui.add_enabled_ui(self.share_mode != 0, |ui| {
                    ui.set_width(260.0);
                    widgets::slider(
                        ui,
                        tr("Volume dans le micro"),
                        &mut self.share_volume,
                        0.0..=1.5,
                        0.6,
                        pct,
                    );
                });
            });
            ui.add_space(10.0);

            match self.share_mode {
                1 => {
                    let mut names: Vec<(String, bool, bool)> = Vec::new(); // (exe, lancée, joue)
                    for a in &self.feed.seen_apps() {
                        match names.iter_mut().find(|n| n.0.eq_ignore_ascii_case(&a.exe)) {
                            Some(n) => n.2 |= a.active,
                            None => names.push((a.exe.clone(), true, a.active)),
                        }
                    }
                    for n in &self.share_apps {
                        if !names.iter().any(|x| x.0.eq_ignore_ascii_case(n)) {
                            names.push((n.clone(), false, false));
                        }
                    }
                    if names.is_empty() {
                        ui.label(
                            RichText::new(tr("Aucune appli ne joue de son. Lance ta musique ou ton jeu, il apparaîtra ici."))
                                .color(TEXT_FAINT),
                        );
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                        for (exe, running, playing) in names {
                            let mut on =
                                self.share_apps.iter().any(|n| n.eq_ignore_ascii_case(&exe));
                            if app_tile(ui, &exe, running, playing, &mut on) {
                                if on {
                                    self.share_apps.push(exe.clone());
                                } else {
                                    self.share_apps.retain(|n| !n.eq_ignore_ascii_case(&exe));
                                }
                            }
                        }
                    });
                }
                2 => widgets::notice(
                    ui,
                    icon::WARNING_CIRCLE,
                    accent(),
                    tr("Tout ce que tu entends part dans le micro, y compris la voix des gens en appel : \
                     ils s'entendraient eux-mêmes. Pendant un appel, préfère « Applis choisies »."),
                ),
                _ => {}
            }
            for (pid, err) in self.feed.source_errors() {
                let name = loopback::process_exe(pid).unwrap_or_else(|| pid.to_string());
                widgets::notice(
                    ui,
                    icon::WARNING_CIRCLE,
                    DANGER,
                    &trf!("Capture de {} impossible : {}", name, err),
                );
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                section_label(ui, tr("Envoyé dans le micro"));
                widgets::hmeter(ui, self.level, 220.0);
            });
        });
    }

    // ═══════════════════════════ page Soundboard ═══════════════════════════

    pub fn board_page(&mut self, ui: &mut Ui, has_mic: bool, open_system: &mut bool) {
        if !has_mic {
            widgets::notice(
                ui,
                icon::INFO,
                TEXT_MUTED,
                tr("Pour que les autres entendent tes sons, active l'APO sur ton micro (Intégration Windows). \
                 En attendant, les sons ne jouent que dans ton casque."),
            );
            ui.add_space(6.0);
            if widgets::primary_button(ui, icon::WINDOWS_LOGO, tr("Intégration Windows"), false)
                .clicked()
            {
                *open_system = true;
            }
            ui.add_space(10.0);
        }

        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let picking = self.picking.is_some();
                let r = ui
                    .add_enabled_ui(!picking, |ui| {
                        widgets::primary_button(ui, icon::PLUS, tr("Ajouter des sons"), true)
                    })
                    .inner;
                if r.clicked() {
                    self.picking = Some(std::thread::spawn(filepick::pick_audio_files));
                }
                if widgets::primary_button(ui, icon::STOP, tr("Tout arrêter"), false).clicked() {
                    self.stop_all();
                }
                let failed = self.failed_hotkeys();
                let stop_label = self
                    .stop_hotkey
                    .map_or(tr("Raccourci…").to_string(), |h| h.label());
                let r = widgets::chip(ui, &stop_label, self.stop_hotkey.is_some())
                    .on_hover_text(match self.stop_hotkey {
                        Some(h) if failed.contains(&h) => tr("Déjà utilisé par une autre appli : choisis-en un autre."),
                        _ => tr("Raccourci global pour « Tout arrêter » (clic pour le changer, clic droit pour le retirer)"),
                    });
                if r.clicked() {
                    self.capturing = Some(Target::StopAll);
                }
                if r.secondary_clicked() {
                    self.stop_hotkey = None;
                }
                ui.add_space(18.0);
                ui.vertical(|ui| {
                    ui.set_width(220.0);
                    widgets::slider(
                        ui,
                        tr("Dans le micro"),
                        &mut self.board_mic,
                        0.0..=1.5,
                        0.8,
                        pct,
                    );
                });
                ui.add_space(12.0);
                let mic_monitor = self.mic_monitor;
                ui.vertical(|ui| {
                    ui.set_width(220.0);
                    ui.add_enabled_ui(!mic_monitor, |ui| {
                        widgets::slider(
                            ui,
                            tr("Dans ton casque"),
                            &mut self.board_monitor,
                            0.0..=1.5,
                            0.5,
                            pct,
                        )
                    })
                    .response
                    .on_disabled_hover_text(
                        tr("« M'entendre dans le casque » est actif : tes sons passent déjà par ton micro."),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    listening_chip(ui, has_mic, self.listening());
                });
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(
                        tr("Clic : jouer · clic droit : raccourci, volume, renommer, retirer · les raccourcis marchent \
                     partout, même en jeu · glisse des fichiers audio sur la fenêtre pour les ajouter"),
                    )
                    .size(12.0)
                    .color(TEXT_FAINT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !self.sounds.is_empty()
                        && widgets::chip(ui, tr("Raccourcis auto (Ctrl+Maj+1…9)"), false)
                            .on_hover_text(tr("Donne Ctrl+Maj+1 à 9 aux premiers sons sans raccourci, et Ctrl+Maj+0 à « Tout arrêter »."))
                            .clicked()
                    {
                        self.auto_hotkeys();
                    }
                });
            });
        });
        ui.add_space(14.0);
        self.capture_modal(&ui.ctx().clone());

        if self.sounds.is_empty() {
            empty_board(ui);
            return;
        }

        let mut play = None;
        let mut remove = None;
        let gap = 10.0;
        let w = 176.0;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(gap, gap);
            for i in 0..self.sounds.len() {
                let (r, removed) = self.pad(ui, i, w);
                if r.clicked() {
                    play = Some(i);
                }
                if removed {
                    remove = Some(i);
                }
            }
        });
        if let Some(i) = play {
            self.play(i);
        }
        if let Some(i) = remove {
            let id = self.sounds[i].id;
            self.feed.player.stop(id);
            self.sounds.remove(i);
        }
    }

    /// Un pad de la soundboard. Retourne (réponse du clic, retiré ?).
    fn pad(&mut self, ui: &mut Ui, i: usize, w: f32) -> (egui::Response, bool) {
        let failed = self.failed_hotkeys();
        let (rect, resp) = ui.allocate_exact_size(vec2(w, 92.0), Sense::click());
        let s = &self.sounds[i];
        let hk_failed = s.hotkey.is_some_and(|h| failed.contains(&h));
        let playing = s.started.is_some();
        let ready = s.clip.is_some();
        let resp = resp.on_hover_cursor(if ready {
            CursorIcon::PointingHand
        } else {
            CursorIcon::Default
        });
        let h = motion::hover(ui, &resp);
        let on = motion::toward(ui, ("pad-joue", s.id), playing);
        let shown = motion::appear(ui, ("pad", s.id), (), 0.25);
        let rect = rect.shrink(1.5 * motion::press(ui, &resp) + 4.0 * (1.0 - shown));
        let mut painter = ui.painter().clone();
        painter.multiply_opacity(shown);
        let p = &painter;
        // Le départ d'un son : un liseré qui s'écarte du pad.
        if let Some(t) = s.started.filter(|_| motion::enabled()) {
            let t = motion::ease(t.elapsed().as_secs_f32() / 0.4);
            if t < 1.0 {
                let ring = Stroke::new(1.5, accent().gamma_multiply(0.7 * (1.0 - t)));
                p.rect_stroke(rect.expand(5.0 * t), 10.0 + 5.0 * t, ring, StrokeKind::Inside);
                ui.ctx().request_repaint();
            }
        }
        let fill = mix(mix(SURFACE, SURFACE_2, h), accent().gamma_multiply(0.10), on);
        let stroke = mix(mix(BORDER, BORDER_STRONG, h), accent(), on);
        p.rect(
            rect,
            10.0,
            fill,
            Stroke::new(1.0, stroke),
            StrokeKind::Inside,
        );

        if let (Some(clip), Some(t)) = (&s.clip, s.started) {
            wave_bars(p, rect.min + vec2(15.0, 18.0), clip, t.elapsed().as_secs_f32());
        } else {
            let (ic, color) = if s.error.is_some() {
                (icon::WARNING_CIRCLE, DANGER)
            } else {
                (icon::MUSIC_NOTE, TEXT_MUTED)
            };
            p.text(
                rect.min + vec2(14.0, 18.0),
                Align2::LEFT_CENTER,
                ic,
                body(17.0),
                color,
            );
        }
        if let Some(hk) = s.hotkey {
            // Le raccourci, en petite touche de clavier (rouge s'il est déjà pris ailleurs).
            let color = if hk_failed { DANGER } else { TEXT_MUTED };
            let g = p.layout_no_wrap(hk.label(), mono(10.5), color);
            let key = Rect::from_min_size(
                pos2(rect.right() - 10.0 - g.size().x - 10.0, rect.top() + 9.0),
                vec2(g.size().x + 10.0, 18.0),
            );
            p.rect(
                key,
                4.0,
                SURFACE_3,
                Stroke::new(1.0, if hk_failed { DANGER } else { BORDER_STRONG }),
                StrokeKind::Inside,
            );
            p.galley(key.min + vec2(5.0, (18.0 - g.size().y) / 2.0), g, color);
        }
        let name = p.layout(s.name.clone(), semibold(13.5), TEXT, w - 28.0);
        let name_rect = Rect::from_min_size(rect.min + vec2(14.0, 34.0), vec2(w - 28.0, 36.0));
        p.with_clip_rect(name_rect)
            .galley(name_rect.min, name, TEXT);
        let sub = match (&s.error, ready) {
            (Some(_), _) => tr("illisible").to_string(),
            (None, false) => tr("chargement…").to_string(),
            (None, true) => format!("{:.1} s", s.duration()),
        };
        p.text(
            pos2(rect.left() + 14.0, rect.bottom() - 13.0),
            Align2::LEFT_CENTER,
            sub,
            mono(11.0),
            TEXT_FAINT,
        );
        if let Some(t) = s.started {
            let k = (t.elapsed().as_secs_f32() / s.duration().max(0.01)).clamp(0.0, 1.0);
            let bar = Rect::from_min_max(
                pos2(rect.left() + 10.0, rect.bottom() - 4.0),
                pos2(rect.right() - 10.0, rect.bottom() - 2.0),
            );
            p.rect_filled(bar, 1.0, SURFACE_3);
            p.rect_filled(
                Rect::from_min_size(bar.min, vec2(bar.width() * k, bar.height())),
                1.0,
                accent(),
            );
        }
        let resp = match (&s.error, hk_failed) {
            (Some(e), _) => resp.on_hover_text(e.clone()),
            (None, true) => resp.on_hover_text(
                tr("Ce raccourci est déjà utilisé par une autre appli : clic droit → Raccourci pour en choisir un autre."),
            ),
            _ => resp,
        };

        let mut removed = false;
        let id = s.id;
        resp.context_menu(|ui| {
            ui.set_width(220.0);
            let s = &mut self.sounds[i];
            if self.renaming == Some(id) {
                let r = ui.text_edit_singleline(&mut s.name);
                if r.lost_focus() {
                    self.renaming = None;
                }
                r.request_focus();
            } else {
                ui.label(RichText::new(&s.name).font(semibold(13.0)).color(TEXT));
            }
            ui.add_space(4.0);
            widgets::slider(ui, tr("Volume"), &mut s.volume, 0.0..=1.5, 1.0, pct);
            ui.add_space(8.0);
            let current = s.hotkey;
            ui.horizontal(|ui| {
                section_label(ui, tr("Raccourci"));
                ui.label(
                    RichText::new(current.map_or(tr("aucun").to_string(), |h| h.label()))
                        .font(mono(12.0))
                        .color(if current.is_some() { TEXT } else { TEXT_FAINT }),
                );
            });
            ui.horizontal(|ui| {
                if ui.button(trf!("{}  Définir…", icon::KEYBOARD)).clicked() {
                    self.capturing = Some(Target::Sound(id));
                    ui.close();
                }
                if current.is_some() && ui.button(tr("Retirer le raccourci")).clicked() {
                    self.assign(Target::Sound(id), None);
                }
            });
            ui.add_space(6.0);
            if ui
                .button(trf!("{}  Renommer", icon::PENCIL_SIMPLE))
                .clicked()
            {
                self.renaming = Some(id);
            }
            if ui.button(trf!("{}  Arrêter", icon::STOP)).clicked() {
                self.feed.player.stop(id);
                self.sounds[i].started = None;
                ui.close();
            }
            if ui
                .button(RichText::new(trf!("{}  Retirer", icon::TRASH)).color(DANGER))
                .clicked()
            {
                removed = true;
                ui.close();
            }
        });
        (resp, removed)
    }
}

// ───────────────────────── morceaux d'interface ─────────────────────────

/// Quatre barres qui suivent le vrai son du pad : son niveau maintenant, et juste avant.
fn wave_bars(p: &egui::Painter, left: egui::Pos2, clip: &Clip, secs: f32) {
    const STEP: usize = RATE as usize / 25; // 40 ms par barre
    let end = (secs * RATE as f32) as usize;
    for k in 0..4 {
        let to = end.saturating_sub(k * STEP).min(clip.len());
        let peak = clip[to.saturating_sub(STEP)..to]
            .iter()
            .map(|[l, r]| l.unsigned_abs().max(r.unsigned_abs()))
            .max()
            .unwrap_or(0);
        let h = 3.0 + 13.0 * (peak as f32 / 32768.0).sqrt();
        let x = left.x + (3 - k) as f32 * 4.5;
        p.rect_filled(
            Rect::from_center_size(pos2(x + 1.25, left.y), vec2(2.5, h)),
            1.25,
            accent(),
        );
    }
}

fn pct(x: f32) -> String {
    format!("{:.0} %", x * 100.0)
}

fn note_name(f: f32) -> String {
    let midi = (69.0 + 12.0 * (f / 440.0).log2()).round() as i32;
    let n = tr(NOTE_NAMES[midi.rem_euclid(12) as usize]);
    format!("{n}{}", midi / 12 - 1)
}

fn card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(10)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// Nombre de cases de la grille des effets (7 effets + le résumé).
const FX_SLOTS: usize = 8;
/// Hauteur commune à toutes les cartes d'effet.
const FX_CARD_H: f32 = 282.0;

const FX_NAMES: [(&str, &str); 7] = [
    (icon::MAGIC_WAND, "Autotune"),
    (icon::ARROWS_DOWN_UP, "Hauteur"),
    (icon::ROBOT, "Robot"),
    (icon::RADIO, "Radio"),
    (icon::TIMER, "Écho"),
    (icon::CHURCH, "Réverb"),
    (icon::FUNNEL, "Porte de bruit"),
];

fn fx_flags(v: &mut VoiceSettings) -> [&mut bool; 7] {
    [
        &mut v.tune_on,
        &mut v.pitch_on,
        &mut v.robot_on,
        &mut v.radio_on,
        &mut v.echo_on,
        &mut v.reverb_on,
        &mut v.gate_on,
    ]
}

/// Une case de la grille : l'effet n° `k` (ou le résumé en dernier).
fn fx_slot(ui: &mut Ui, k: usize, w: f32, v: &mut VoiceSettings, pitch: f32) {
    match k {
        0 => {
            // La note chantée remplace la description quand l'autotune entend ta voix.
            let sub = if v.tune_on && pitch > 0.0 {
                trf!("Tu chantes : {}  ({} Hz)", note_name(pitch), format_args!("{pitch:.0}"))
            } else {
                tr("Cale ta voix sur les notes").to_string()
            };
            fx_card(ui, w, 0, &sub, Some(&mut v.tune_on), |ui| {
                let inner = ui.available_width();
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.vertical(|ui| {
                        section_label(ui, tr("Tonalité"));
                        egui::ComboBox::from_id_salt("tune-key")
                            .width(78.0)
                            .selected_text(tr(NOTE_NAMES[v.tune_key as usize % 12]))
                            .show_ui(ui, |ui| {
                                for (k, n) in NOTE_NAMES.iter().enumerate() {
                                    ui.selectable_value(&mut v.tune_key, k as u32, tr(n));
                                }
                            });
                    });
                    ui.vertical(|ui| {
                        section_label(ui, tr("Gamme"));
                        egui::ComboBox::from_id_salt("tune-scale")
                            .width((inner - 78.0 - 30.0).max(90.0))
                            .selected_text(tr(SCALES[v.tune_scale as usize % SCALES.len()].0))
                            .show_ui(ui, |ui| {
                                for (k, (n, _)) in SCALES.iter().enumerate() {
                                    ui.selectable_value(&mut v.tune_scale, k as u32, tr(n));
                                }
                            });
                    });
                });
                ui.add_space(4.0);
                widgets::slider(
                    ui,
                    tr("Vitesse"),
                    &mut v.tune_speed_ms,
                    0.0..=200.0,
                    20.0,
                    |x| {
                        if x < 1.0 {
                            tr("robot").into()
                        } else {
                            format!("{x:.0} ms")
                        }
                    },
                );
                widgets::slider(ui, tr("Intensité"), &mut v.tune_amount, 0.0..=1.0, 1.0, pct);
            })
        }
        1 => fx_card(
            ui,
            w,
            1,
            tr("Plus grave ou plus aiguë"),
            Some(&mut v.pitch_on),
            |ui| {
                widgets::slider(
                    ui,
                    tr("Demi-tons"),
                    &mut v.pitch_semitones,
                    -12.0..=12.0,
                    0.0,
                    |x| format!("{x:+.1}"),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    for (label, st) in [
                        (tr("Démon"), -8.0),
                        (tr("Grave"), -4.0),
                        (tr("Aigu"), 4.0),
                        (tr("Écureuil"), 9.0),
                    ] {
                        if widgets::chip(ui, label, (v.pitch_semitones - st).abs() < 0.05).clicked()
                        {
                            v.pitch_semitones = st;
                        }
                    }
                });
            },
        ),
        2 => fx_card(ui, w, 2, tr("Voix métallique"), Some(&mut v.robot_on), |ui| {
            widgets::slider(
                ui,
                tr("Fréquence"),
                &mut v.robot_freq,
                10.0..=400.0,
                60.0,
                |x| format!("{x:.0} Hz"),
            );
        }),
        3 => fx_card(
            ui,
            w,
            3,
            tr("Talkie-walkie, téléphone"),
            Some(&mut v.radio_on),
            |ui| {
                widgets::slider(ui, tr("Saturation"), &mut v.radio_drive, 0.0..=1.0, 0.4, pct);
            },
        ),
        4 => fx_card(ui, w, 4, tr("Répète ta voix"), Some(&mut v.echo_on), |ui| {
            widgets::slider(ui, tr("Délai"), &mut v.echo_ms, 20.0..=1000.0, 280.0, |x| {
                format!("{x:.0} ms")
            });
            widgets::slider(
                ui,
                tr("Répétitions"),
                &mut v.echo_feedback,
                0.0..=0.9,
                0.35,
                pct,
            );
            widgets::slider(ui, tr("Mélange"), &mut v.echo_mix, 0.0..=1.0, 0.35, pct);
        }),
        5 => fx_card(
            ui,
            w,
            5,
            tr("De la pièce à la cathédrale"),
            Some(&mut v.reverb_on),
            |ui| {
                widgets::slider(ui, tr("Taille"), &mut v.reverb_size, 0.0..=1.0, 0.6, pct);
                widgets::slider(ui, tr("Mélange"), &mut v.reverb_mix, 0.0..=1.0, 0.25, pct);
            },
        ),
        6 => fx_card(
            ui,
            w,
            6,
            tr("Silence entre tes phrases"),
            Some(&mut v.gate_on),
            |ui| {
                widgets::slider(ui, tr("Seuil"), &mut v.gate_db, -80.0..=-10.0, -50.0, |x| {
                    format!("{x:.0} dB")
                });
            },
        ),
        _ => summary_card(ui, w, v),
    }
}

/// Le cadre commun : même taille pour toutes les cartes, contenu aligné en haut.
/// `lit` : 1 = effet allumé.
fn card_frame(ui: &mut Ui, w: f32, lit: f32, content: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(
            1.0,
            mix(BORDER, accent().gamma_multiply(0.7), lit),
        ))
        .corner_radius(10)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            // La rangée est horizontale : on force l'empilement vertical dans la carte.
            ui.vertical(|ui| {
                ui.set_width(w - 30.0);
                ui.set_min_height(FX_CARD_H - 30.0);
                content(ui);
            });
        });
}

/// En-tête commun : tuile d'icône, nom, description, interrupteur, puis un filet.
fn card_header(ui: &mut Ui, ic: &str, title: &str, subtitle: &str, on: Option<&mut bool>) {
    let lit = motion::toward(ui, ("effet", title), on.as_ref().is_none_or(|b| **b));
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
        ui.painter()
            .rect_filled(r, 9.0, mix(SURFACE_3, accent().gamma_multiply(0.16), lit));
        ui.painter().text(
            r.center(),
            Align2::CENTER_CENTER,
            ic,
            body(18.0),
            mix(TEXT_MUTED, accent(), lit),
        );
        ui.add_space(2.0);
        let text_w = ui.available_width() - if on.is_some() { 44.0 } else { 0.0 };
        ui.vertical(|ui| {
            ui.set_width(text_w);
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.label(RichText::new(title).font(semibold(14.0)).color(TEXT));
            ui.add(
                egui::Label::new(RichText::new(subtitle).size(12.0).color(TEXT_MUTED)).truncate(),
            );
        });
        if let Some(on) = on {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                widgets::switch(ui, on);
            });
        }
    });
    ui.add_space(12.0);
    let y = ui.cursor().top();
    ui.painter()
        .hline(ui.max_rect().x_range(), y, Stroke::new(1.0, BORDER));
    ui.add_space(14.0);
}

/// Carte d'un effet : en-tête commun, puis ses réglages (grisés quand l'effet est coupé).
fn fx_card(
    ui: &mut Ui,
    w: f32,
    k: usize,
    subtitle: &str,
    on: Option<&mut bool>,
    content: impl FnOnce(&mut Ui),
) {
    let (ic, title) = (FX_NAMES[k].0, tr(FX_NAMES[k].1));
    let Some(on) = on else { return };
    let active = *on;
    let lit = motion::toward(ui, ("effet", title), active);
    card_frame(ui, w, lit, |ui| {
        card_header(ui, ic, title, subtitle, Some(on));
        ui.add_enabled_ui(active, content);
    });
}

/// Dernière case : ce qui est allumé, et un bouton pour tout couper.
fn summary_card(ui: &mut Ui, w: f32, v: &mut VoiceSettings) {
    let on: Vec<usize> = fx_flags(v)
        .iter()
        .enumerate()
        .filter(|(_, b)| ***b)
        .map(|(i, _)| i)
        .collect();
    card_frame(ui, w, 0.0, |ui| {
        let sub = match on.len() {
            0 => tr("Aucun effet allumé").to_string(),
            1 => tr("1 effet allumé").to_string(),
            n => trf!("{} effets allumés", n),
        };
        card_header(ui, icon::SPARKLE, tr("Effets actifs"), &sub, None);
        if on.is_empty() {
            ui.label(
                RichText::new(
                    tr("Ta voix passe telle quelle. Allume un effet ou choisis un préréglage."),
                )
                .size(12.5)
                .color(TEXT_FAINT),
            );
            return;
        }
        let mut off = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            for &i in &on {
                if widgets::chip(ui, &format!("{}  {}", tr(FX_NAMES[i].1), icon::X), true)
                    .on_hover_text(tr("Couper cet effet"))
                    .clicked()
                {
                    off = Some(i);
                }
            }
        });
        if let Some(i) = off {
            *fx_flags(v)[i] = false;
        }
        ui.add_space(12.0);
        if widgets::primary_button(ui, icon::SPEAKER_SIMPLE_X, tr("Tout couper"), false).clicked() {
            for b in fx_flags(v) {
                *b = false;
            }
        }
    });
}

fn listening_chip(ui: &mut Ui, linked: bool, listening: bool) {
    let (dot, txt) = match (linked, listening) {
        (true, true) => (accent(), tr("Une appli écoute ton micro")),
        (true, false) => (TEXT_MUTED, tr("Personne n'écoute ton micro")),
        (false, _) => (DANGER, tr("APO du micro non joignable")),
    };
    let galley = ui
        .painter()
        .layout_no_wrap(txt.into(), semibold(12.0), TEXT_MUTED);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(30.0, 12.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        13.0,
        SURFACE_2,
        Stroke::new(1.0, BORDER),
        StrokeKind::Inside,
    );
    let c = pos2(rect.left() + 13.0, rect.center().y);
    // Une onde qui part du point : c'est en direct.
    if linked
        && listening
        && let Some(t) = motion::cycle(ui, 2.0)
    {
        p.circle_filled(c, 3.5 + 5.0 * motion::ease(t), dot.gamma_multiply(0.35 * (1.0 - t)));
    }
    p.circle_filled(c, 3.5, dot);
    p.galley(
        pos2(rect.left() + 23.0, rect.center().y - galley.size().y / 2.0),
        galley,
        TEXT_MUTED,
    );
    resp.on_hover_text(
        tr("Le son n'est envoyé que quand une appli (Discord, OBS…) utilise ton micro.\n\
         Les effets de voix, eux, s'appliquent toujours."),
    );
}

/// Tuile d'appli à partager. Retourne `true` si l'interrupteur a changé.
fn app_tile(ui: &mut Ui, exe: &str, running: bool, playing: bool, on: &mut bool) -> bool {
    let mut changed = false;
    let lit = motion::toward(ui, ("appli", exe), *on);
    Frame::new()
        .fill(mix(SURFACE_2, accent().gamma_multiply(0.08), lit))
        .stroke(Stroke::new(
            1.0,
            mix(BORDER, accent().gamma_multiply(0.6), lit),
        ))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(200.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(icon::APP_WINDOW)
                        .size(16.0)
                        .color(if running { TEXT } else { TEXT_FAINT }),
                );
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(loopback::app_name(exe))
                            .font(semibold(13.0))
                            .color(if running { TEXT } else { TEXT_FAINT }),
                    );
                    let (t, c) = match (running, playing) {
                        (true, true) => (tr("joue du son"), accent()),
                        (true, false) => (tr("silencieuse"), TEXT_FAINT),
                        (false, _) => (tr("pas lancée"), TEXT_FAINT),
                    };
                    ui.label(RichText::new(t).size(11.5).color(c));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    changed = widgets::switch(ui, on).changed();
                });
            });
        });
    changed
}

fn no_mic_notice(ui: &mut Ui, open_system: &mut bool) {
    card(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(24.0);
            ui.label(
                RichText::new(icon::MICROPHONE_STAGE)
                    .size(40.0)
                    .color(TEXT_FAINT),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(tr("Active Mixeur sur ton micro"))
                    .font(semibold(16.0))
                    .color(TEXT),
            );
            ui.label(
                RichText::new(
                    tr("Les effets de voix et le son partagé passent par l'APO du micro. \
                     Ouvre Intégration Windows, section Micros, et clique Activer."),
                )
                .color(TEXT_MUTED),
            );
            ui.add_space(12.0);
            if widgets::primary_button(ui, icon::WINDOWS_LOGO, tr("Intégration Windows"), true)
                .clicked()
            {
                *open_system = true;
            }
            ui.add_space(24.0);
        });
    });
}

fn empty_board(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 220.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        12.0,
        SURFACE.gamma_multiply(0.5),
        Stroke::new(1.0, BORDER_STRONG),
        StrokeKind::Inside,
    );
    p.text(
        rect.center() - vec2(0.0, 26.0),
        Align2::CENTER_CENTER,
        icon::FILE_AUDIO,
        body(36.0),
        TEXT_FAINT,
    );
    p.text(
        rect.center() + vec2(0.0, 14.0),
        Align2::CENTER_CENTER,
        tr("Aucun son pour l'instant"),
        semibold(15.0),
        TEXT,
    );
    p.text(
        rect.center() + vec2(0.0, 36.0),
        Align2::CENTER_CENTER,
        tr("Clique « Ajouter des sons » ou glisse des MP3, WAV, OGG, FLAC ici"),
        body(13.0),
        TEXT_MUTED,
    );
}

/// Préréglages de voix complets (remplacent les réglages en cours).
fn presets() -> Vec<(&'static str, VoiceSettings)> {
    let base = VoiceSettings::default();
    vec![
        (tr("Naturel"), base),
        (
            "T-Pain",
            VoiceSettings {
                tune_on: true,
                tune_speed_ms: 0.0,
                tune_scale: 1,
                reverb_on: true,
                reverb_mix: 0.15,
                ..base
            },
        ),
        (
            tr("Chanteur"),
            VoiceSettings {
                tune_on: true,
                tune_speed_ms: 45.0,
                tune_amount: 0.8,
                tune_scale: 1,
                reverb_on: true,
                reverb_size: 0.5,
                reverb_mix: 0.2,
                ..base
            },
        ),
        (
            tr("Robot"),
            VoiceSettings {
                robot_on: true,
                robot_freq: 55.0,
                tune_on: true,
                tune_speed_ms: 0.0,
                tune_scale: 3,
                ..base
            },
        ),
        (
            tr("Démon"),
            VoiceSettings {
                pitch_on: true,
                pitch_semitones: -8.0,
                reverb_on: true,
                reverb_size: 0.8,
                reverb_mix: 0.3,
                ..base
            },
        ),
        (
            tr("Écureuil"),
            VoiceSettings {
                pitch_on: true,
                pitch_semitones: 9.0,
                ..base
            },
        ),
        (
            tr("Talkie"),
            VoiceSettings {
                radio_on: true,
                radio_drive: 0.6,
                gate_on: true,
                ..base
            },
        ),
        (
            tr("Stade"),
            VoiceSettings {
                echo_on: true,
                echo_ms: 420.0,
                echo_feedback: 0.3,
                echo_mix: 0.25,
                reverb_on: true,
                reverb_size: 0.95,
                reverb_mix: 0.35,
                ..base
            },
        ),
    ]
}

/// Suppression de bruit : pleine largeur, au-dessus des effets (ce n'est pas un effet,
/// c'est le nettoyage de base de ta voix).
fn noise_card(ui: &mut Ui, v: &mut VoiceSettings, vad: f32) {
    let on = v.noise_on;
    let lit = motion::toward(ui, ("effet", tr("Suppression de bruit")), on);
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(
            1.0,
            mix(BORDER, accent().gamma_multiply(0.7), lit),
        ))
        .corner_radius(10)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            card_header(
                ui,
                icon::EAR,
                tr("Suppression de bruit"),
                tr("Retire le clavier, la souris, le ventilo et le souffle de ta voix · IA RNNoise, \
                 appliquée avant les effets, la soundboard et la musique"),
                Some(&mut v.noise_on),
            );
            ui.add_enabled_ui(on, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(380.0);
                        widgets::slider(
                            ui,
                            tr("Intensité"),
                            &mut v.noise_strength,
                            0.0..=1.0,
                            0.5,
                            |x| {
                                let mode = if x < 0.34 {
                                    tr("douce")
                                } else if x < 0.67 {
                                    tr("normale")
                                } else {
                                    tr("forte")
                                };
                                format!("{mode} · {:.0} %", x * 100.0)
                            },
                        );
                    });
                    ui.add_space(28.0);
                    // Témoin : tu parles (le son passe) / silence (le bruit est coupé).
                    let threshold = 0.5 + 0.35 * v.noise_strength;
                    let speaking = on && vad >= threshold;
                    let (dot, txt) = if !on {
                        (TEXT_FAINT, tr("Désactivée"))
                    } else if speaking {
                        (accent(), tr("Tu parles : ta voix passe"))
                    } else {
                        (TEXT_MUTED, tr("Silence : le bruit est coupé"))
                    };
                    ui.vertical(|ui| {
                        section_label(ui, tr("En direct"));
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                            let s = motion::toward(ui, "tu-parles", speaking);
                            let halo = accent().gamma_multiply(0.22 * s);
                            ui.painter().circle_filled(r.center(), 4.5 + 4.0 * s, halo);
                            ui.painter().circle_filled(r.center(), 4.5, mix(dot, accent(), s));
                            ui.label(RichText::new(txt).size(13.0).color(TEXT));
                        });
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(
                                tr("Plus c'est fort, plus les bruits entre tes phrases sont coupés.\n\
                                 Si la fin de tes mots est mangée, baisse l'intensité."),
                            )
                            .size(12.0)
                            .color(TEXT_FAINT),
                        );
                    });
                });
            });
        });
}

/// Voix régulière : pleine largeur, comme la suppression de bruit.
fn level_card(ui: &mut Ui, v: &mut VoiceSettings) {
    let on = v.level_on;
    let lit = motion::toward(ui, ("effet", tr("Voix régulière")), on);
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(
            1.0,
            mix(BORDER, accent().gamma_multiply(0.7), lit),
        ))
        .corner_radius(10)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            card_header(
                ui,
                icon::WAVEFORM,
                tr("Voix régulière"),
                tr("Que tu chuchotes ou que tu cries, les autres t'entendent à peu près au même niveau"),
                Some(&mut v.level_on),
            );
            ui.add_enabled_ui(on, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(380.0);
                        widgets::slider(
                            ui,
                            tr("Intensité"),
                            &mut v.level_amount,
                            0.0..=1.0,
                            0.6,
                            pct,
                        );
                    });
                    ui.add_space(28.0);
                    ui.label(
                        RichText::new(tr("Si on entend trop ta pièce entre tes phrases, baisse l'intensité\n\
                             ou allume la suppression de bruit."))
                        .size(12.0)
                        .color(TEXT_FAINT),
                    );
                });
            });
        });
}

/// "M'entendre dans le casque" : ta voix (effets compris) renvoyée dans ta sortie par défaut.
fn monitor_card(ui: &mut Ui, on: &mut bool, db: &mut f32, output: &str) {
    let active = *on;
    let lit = motion::toward(ui, "retour-micro", active);
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(
            1.0,
            mix(BORDER, accent().gamma_multiply(0.7), lit),
        ))
        .corner_radius(10)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                ui.painter().rect_filled(
                    r,
                    9.0,
                    mix(SURFACE_3, accent().gamma_multiply(0.16), lit),
                );
                ui.painter().text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    icon::HEADPHONES,
                    body(18.0),
                    mix(TEXT_MUTED, accent(), lit),
                );
                ui.add_space(2.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(
                        RichText::new(tr("M'entendre dans le casque"))
                            .font(semibold(14.0))
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new(trf!("Ta voix, effets compris, renvoyée dans « {} » : pratique pour régler \
                             l'autotune ou tester un préréglage.", output))
                        .size(12.0)
                        .color(TEXT_MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    widgets::switch(ui, on);
                    ui.add_space(16.0);
                    ui.add_enabled_ui(active, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(240.0);
                            widgets::slider(ui, tr("Volume"), db, -30.0..=6.0, 0.0, |x| {
                                format!("{x:+.0} dB")
                            });
                        });
                    });
                });
            });
        });
}
