//! Sauvegarde des réglages dans %APPDATA%\Mixeur\config.json
//! (périphériques, EQ, gains, routage), rechargés au lancement.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::dsp::biquad::BandSettings;
use crate::dsp::params::NB_BUSES;
use crate::hotkeys::Hotkey;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelKind {
    Microphone,
    System,
    Generic,
    Headphones,
    Speakers,
    Virtual,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct ChannelConfig {
    pub name: String,
    pub kind: ChannelKind,
    pub device: Option<String>,
    pub gain_db: f32,
    pub muted: bool,
    pub eq_on: bool,
    pub bands: Vec<BandSettings>,
    #[serde(default)]
    pub routes: [bool; NB_BUSES],
    /// Baisser le volume d'autant que l'EQ l'augmente (pas de saturation).
    #[serde(default)]
    pub headroom: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct AppConfig {
    pub inputs: Vec<ChannelConfig>,
    pub buses: Vec<ChannelConfig>,
    pub latency_ms: f32,
    #[serde(default)]
    pub studio: StudioConfig,
    /// Fermer la fenêtre la cache dans la zone de notification (Mixeur continue de tourner).
    #[serde(default = "yes")]
    pub close_to_tray: bool,
    /// Table de mixage façon Voicemeeter (entrées → sorties) : seulement si on en a besoin.
    #[serde(default)]
    pub advanced_routing: bool,
    /// "M'entendre dans le casque" : retour du micro (avec ses effets) dans la sortie par défaut.
    #[serde(default)]
    pub monitor_on: bool,
    #[serde(default)]
    pub monitor_db: f32,
    /// Couleur d'accent choisie (RVB) ; absente = celle par défaut.
    #[serde(default)]
    pub accent: Option<[u8; 3]>,
    /// Chercher les mises à jour tout seul (au lancement, puis toutes les 6 heures).
    #[serde(default = "yes")]
    pub auto_update: bool,
    /// Dernière vérification (secondes depuis 1970).
    #[serde(default)]
    pub last_update_check: u64,
    /// Pas de rappel de mise à jour avant ce moment ("Plus tard").
    #[serde(default)]
    pub update_remind_at: u64,
    /// Égaliseur par application.
    #[serde(default)]
    pub app_rules: Vec<crate::appeq::AppRule>,
    /// La musique qui baisse quand quelqu'un parle.
    #[serde(default)]
    pub duck: crate::appvol::DuckConfig,
    /// Garder un signe à l'écran tant que le micro est coupé.
    #[serde(default = "yes")]
    pub mic_badge: bool,
    /// Langue choisie ("fr", "en"…) ; absente = celle de Windows.
    #[serde(default)]
    pub lang: Option<String>,
}

fn yes() -> bool {
    true
}

/// Un son de la soundboard.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct SoundConfig {
    pub name: String,
    pub path: String,
    /// Volume propre au son (0..=1.5).
    pub volume: f32,
    /// Raccourci clavier global.
    #[serde(default)]
    pub hotkey: Option<Hotkey>,
}

/// Soundboard + partage du son des applis dans le micro.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StudioConfig {
    pub sounds: Vec<SoundConfig>,
    /// Volume de la soundboard dans le micro / dans ton casque.
    pub board_mic: f32,
    pub board_monitor: f32,
    /// Volume du son des applis partagées dans le micro.
    pub share_volume: f32,
    /// 0 = coupé, 1 = applis choisies, 2 = tout le PC (sauf Mixeur).
    pub share_mode: u32,
    /// Applis partagées (nom de l'exécutable, ex. "Spotify").
    pub share_apps: Vec<String>,
    /// Raccourci global "Tout arrêter".
    pub stop_hotkey: Option<Hotkey>,
    /// Raccourci global "Couper le micro".
    pub mic_hotkey: Option<Hotkey>,
}

impl Default for StudioConfig {
    fn default() -> Self {
        StudioConfig {
            sounds: Vec::new(),
            board_mic: 0.8,
            board_monitor: 0.5,
            share_volume: 0.6,
            share_mode: 1,
            share_apps: Vec::new(),
            stop_hotkey: None,
            mic_hotkey: None,
        }
    }
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(base).join("Mixeur").join("config.json"))
}

pub fn load() -> Option<AppConfig> {
    let text = std::fs::read_to_string(path()?).ok()?;
    let cfg: AppConfig = serde_json::from_str(&text).ok()?;
    (cfg.buses.len() == NB_BUSES).then_some(cfg)
}

pub fn save(cfg: &AppConfig) {
    let Some(p) = path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(cfg) {
        // Écriture atomique : fichier temporaire puis renommage, pour ne jamais
        // laisser un fichier à moitié écrit si l'appli est coupée pendant la sauvegarde.
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}
