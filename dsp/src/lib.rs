//! Le traitement du son partagé entre l'appli Mixeur et l'APO (la DLL chargée par Windows).
//! Un seul code pour l'EQ : ce que tu vois dans Mixeur est exactement ce que fait l'APO.

pub mod biquad;
pub mod denoise;
pub mod level;
pub mod processor;
pub mod ring;
pub mod shared;
pub mod streams;
pub mod voice;

use biquad::{BandSettings, FilterKind};

pub const NB_BANDS: usize = 8;

/// L'EQ de départ : 8 bandes réparties sur le spectre, toutes à plat.
pub fn default_bands() -> [BandSettings; NB_BANDS] {
    use FilterKind::*;
    let b = |enabled, kind, freq, q| BandSettings {
        enabled,
        kind,
        freq,
        gain_db: 0.0,
        q,
    };
    [
        b(false, HighPass, 40.0, 0.707),
        b(true, LowShelf, 105.0, 0.707),
        b(true, Peak, 250.0, 1.0),
        b(true, Peak, 800.0, 1.0),
        b(true, Peak, 2500.0, 1.0),
        b(true, Peak, 5000.0, 1.0),
        b(true, HighShelf, 10000.0, 0.707),
        b(false, LowPass, 18000.0, 0.707),
    ]
}
