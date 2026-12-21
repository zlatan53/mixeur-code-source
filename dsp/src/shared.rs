//! La zone de mémoire partagée entre Mixeur (ton programme) et l'APO (dans audiodg.exe).
//!
//! Deux processus différents lisent et écrivent la même mémoire : la disposition doit
//! donc être fixe (`#[repr(C)]`) et tout passe par des atomiques — jamais de verrou,
//! l'APO tourne en temps réel.
//!
//! Mixeur écrit : EQ, gain, mute, effets de voix, son injecté (soundboard, applis partagées).
//! L'APO écrit : vumètres, battement de cœur, format.

use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

use crate::biquad::{BandSettings, FilterKind};
use crate::ring::SharedRing;
use crate::voice::{VOICE_WORDS, VoiceSettings};
use crate::{NB_BANDS, default_bands};

/// "MXAP" : permet de vérifier qu'on lit bien notre structure.
pub const MAGIC: u32 = 0x4D58_4150;
/// À incrémenter si la disposition change (Mixeur et l'APO doivent être d'accord).
/// 2 : effets de voix + anneau d'injection. 3 : suppression de bruit, 32 cases de voix.
pub const LAYOUT: u32 = 3;

/// Nom de la zone partagée d'un périphérique (GUID en minuscules).
pub fn mapping_name(endpoint_guid: &str) -> String {
    format!("Global\\Mixeur.Apo.{}", endpoint_guid.to_ascii_lowercase())
}

/// Fichier de réglages d'un périphérique, relu par l'APO au démarrage du moteur audio.
pub fn settings_path(program_data: &str, endpoint_guid: &str) -> String {
    format!(
        "{program_data}\\Mixeur\\apo-{}.json",
        endpoint_guid.to_ascii_lowercase()
    )
}

#[inline]
fn f(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}
#[inline]
fn set_f(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed)
}

#[repr(C)]
#[derive(Default)]
pub struct SharedBand {
    pub enabled: AtomicU32,
    pub kind: AtomicU32,
    pub freq: AtomicU32,
    pub gain_db: AtomicU32,
    pub q: AtomicU32,
}

#[repr(C)]
#[derive(Default)]
pub struct SharedBlock {
    pub magic: AtomicU32,
    pub layout: AtomicU32,
    /// Incrémenté par Mixeur à chaque changement d'EQ : l'APO ne recalcule ses filtres que là.
    pub eq_version: AtomicU32,
    pub eq_bypass: AtomicU32,
    pub gain_db: AtomicU32,
    pub muted: AtomicU32,
    pub bands: [SharedBand; NB_BANDS],
    pub peak_in: [AtomicU32; 2],
    pub peak_out: [AtomicU32; 2],
    /// Incrémenté par l'APO à chaque bloc traité : Mixeur voit s'il est vivant.
    pub heartbeat: AtomicU32,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU32,
    /// Incrémenté par Mixeur quand les effets de voix changent.
    pub voice_version: AtomicU32,
    pub voice: [AtomicU32; VOICE_WORDS],
    /// Hauteur de voix détectée par l'autotune (Hz, bits f32), pour l'affichage.
    pub voice_pitch: AtomicU32,
    /// Probabilité de voix de la suppression de bruit (0..1, bits f32), pour l'affichage.
    pub voice_vad: AtomicU32,
    /// Son ajouté par Mixeur à la sortie de l'APO (soundboard, applis partagées).
    pub inject: SharedRing,
}

/// Les réglages "utilisateur" d'un périphérique, tels qu'on les sauvegarde.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApoSettings {
    pub gain_db: f32,
    pub muted: bool,
    pub eq_on: bool,
    pub bands: [BandSettings; NB_BANDS],
    pub voice: VoiceSettings,
}

impl Default for ApoSettings {
    fn default() -> Self {
        ApoSettings {
            gain_db: 0.0,
            muted: false,
            eq_on: true,
            bands: default_bands(),
            voice: VoiceSettings::default(),
        }
    }
}

impl SharedBlock {
    /// Alloué directement à zéro sur le tas (la structure fait ~70 Ko : pas sur la pile).
    pub fn boxed() -> Box<SharedBlock> {
        // Tout à zéro est un état valide pour des atomiques.
        unsafe { Box::<SharedBlock>::new_zeroed().assume_init() }
    }

    pub fn voice_settings(&self) -> VoiceSettings {
        let w = std::array::from_fn(|i| self.voice[i].load(Ordering::Relaxed));
        VoiceSettings::from_words(&w)
    }

    pub fn is_valid(&self) -> bool {
        self.magic.load(Ordering::Acquire) == MAGIC && self.layout.load(Ordering::Relaxed) == LAYOUT
    }

    /// Écrit des réglages complets et marque la structure comme valide.
    pub fn init(&self, s: &ApoSettings) {
        self.layout.store(LAYOUT, Ordering::Relaxed);
        self.apply(s);
        self.magic.store(MAGIC, Ordering::Release);
    }

    pub fn band(&self, i: usize) -> BandSettings {
        let b = &self.bands[i];
        BandSettings {
            enabled: b.enabled.load(Ordering::Relaxed) != 0,
            kind: FilterKind::from_u32(b.kind.load(Ordering::Relaxed)),
            freq: f(&b.freq),
            gain_db: f(&b.gain_db),
            q: f(&b.q),
        }
    }

    pub fn settings(&self) -> ApoSettings {
        ApoSettings {
            gain_db: f(&self.gain_db),
            muted: self.muted.load(Ordering::Relaxed) != 0,
            eq_on: self.eq_bypass.load(Ordering::Relaxed) == 0,
            bands: std::array::from_fn(|i| self.band(i)),
            voice: self.voice_settings(),
        }
    }

    /// Pousse des réglages ; ne touche l'EQ (et sa version) que s'il a changé.
    pub fn apply(&self, s: &ApoSettings) {
        set_f(&self.gain_db, s.gain_db);
        self.muted.store(s.muted as u32, Ordering::Relaxed);
        let mut eq_changed = (self.eq_bypass.load(Ordering::Relaxed) == 0) != s.eq_on;
        self.eq_bypass.store(!s.eq_on as u32, Ordering::Relaxed);
        for (i, nb) in s.bands.iter().enumerate() {
            if self.band(i) != *nb {
                let b = &self.bands[i];
                b.enabled.store(nb.enabled as u32, Ordering::Relaxed);
                b.kind.store(nb.kind.to_u32(), Ordering::Relaxed);
                set_f(&b.freq, nb.freq);
                set_f(&b.gain_db, nb.gain_db);
                set_f(&b.q, nb.q);
                eq_changed = true;
            }
        }
        if eq_changed {
            self.eq_version.fetch_add(1, Ordering::Release);
        }
        let words = s.voice.to_words();
        let mut voice_changed = false;
        for (a, w) in self.voice.iter().zip(words) {
            if a.swap(w, Ordering::Relaxed) != w {
                voice_changed = true;
            }
        }
        if voice_changed {
            self.voice_version.fetch_add(1, Ordering::Release);
        }
    }

    pub fn gain(&self) -> f32 {
        f(&self.gain_db)
    }

    /// Garde le maximum (vumètres crête). Les f32 ≥ 0 se comparent via leurs bits.
    #[inline]
    pub fn store_peak(a: &AtomicU32, v: f32) {
        a.fetch_max(v.max(0.0).to_bits(), Ordering::Relaxed);
    }

    /// Lit et remet à zéro une crête.
    pub fn take_peak(a: &AtomicU32) -> f32 {
        f32::from_bits(a.swap(0, Ordering::Relaxed))
    }
}
