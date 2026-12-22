//! Préréglages d'égaliseur pour l'écoute de musique.
//!
//! Principe : corriger de peu, avec des filtres larges (Q bas), et creuser plutôt que booster.
//! Ce sont des points de départ : sans connaître le casque, aucune courbe ne peut corriger
//! ses défauts précis, seulement orienter le son.
//!
//! Chaque bande garde le rôle qu'elle a dans le mode simple (graves, présence, aigus…) : les
//! curseurs restent justes après avoir choisi un préréglage.

use crate::dsp::biquad::{BandSettings, Coeffs};
use crate::dsp::params::{NB_BANDS, default_bands};

pub struct MusicPreset {
    pub name: &'static str,
    pub hint: &'static str,
    /// (fréquence, gain dB, Q) des bandes 2 à 7 : graves, bas-médiums, médiums, présence,
    /// brillance, aigus. Les bandes 1 et 8 (passe-haut / passe-bas) restent éteintes.
    bands: [(f32, f32, f32); 6],
}

const S: f32 = 0.707;

pub const MUSIC: [MusicPreset; 8] = [
    MusicPreset {
        name: "Hi-Fi",
        hint: "L'équilibre pour tout écouter : un peu plus d'assise et d'air, voix intactes.",
        bands: [
            (90.0, 2.5, S),
            (220.0, -1.0, 0.9),
            (800.0, 0.0, 1.0),
            (2500.0, 0.0, 1.0),
            (5000.0, 0.0, 1.0),
            (11000.0, 1.5, S),
        ],
    },
    MusicPreset {
        name: "Grave profond",
        hint: "Du grave qui descend sans déborder sur les voix. Électro, hip-hop, bandes originales.",
        bands: [
            (80.0, 5.0, S),
            (200.0, -2.0, 0.8),
            (800.0, 0.0, 1.0),
            (2500.0, 0.0, 1.0),
            (5000.0, 0.0, 1.0),
            (11000.0, 1.0, S),
        ],
    },
    MusicPreset {
        name: "Détail",
        hint: "Bas-médiums allégés et aigus aérés pour entendre les petits détails du mixage.",
        bands: [
            (105.0, 0.0, S),
            (250.0, -1.5, 0.8),
            (800.0, 0.0, 1.0),
            (2500.0, 1.0, 0.9),
            (5000.0, 1.0, 1.0),
            (11000.0, 2.5, S),
        ],
    },
    MusicPreset {
        name: "Voix et acoustique",
        hint: "Voix et instruments au premier plan, sifflantes adoucies. Jazz, folk, chanson.",
        bands: [
            (105.0, 0.0, S),
            (220.0, 1.0, 0.8),
            (900.0, 0.5, 0.8),
            (2800.0, 1.5, 0.8),
            (6500.0, -1.5, 2.0),
            (11000.0, 1.5, S),
        ],
    },
    MusicPreset {
        name: "Scène large",
        hint: "Haut-médiums en retrait : le son paraît moins collé à l'oreille. Live, classique.",
        bands: [
            (90.0, 1.5, S),
            (250.0, -1.0, 0.8),
            (800.0, 0.0, 1.0),
            (2500.0, -2.0, 0.7),
            (5000.0, 0.0, 1.0),
            (11000.0, 2.0, S),
        ],
    },
    MusicPreset {
        name: "Analogique",
        hint: "Rond et doux, dans l'esprit d'une platine vinyle. Soul, rock ancien, lo-fi.",
        bands: [
            (110.0, 2.0, S),
            (250.0, 1.0, 0.7),
            (800.0, 0.0, 1.0),
            (3000.0, -1.0, 0.8),
            (5000.0, 0.0, 1.0),
            (9000.0, -2.0, S),
        ],
    },
    MusicPreset {
        name: "Écoute longue",
        hint: "Adoucit les zones qui fatiguent l'oreille, pour écouter des heures.",
        bands: [
            (100.0, 1.0, S),
            (250.0, 0.0, 1.0),
            (800.0, 0.0, 1.0),
            (3200.0, -2.0, 0.9),
            (6500.0, -2.5, 1.2),
            (10000.0, -1.0, S),
        ],
    },
    MusicPreset {
        name: "Bas volume",
        hint: "À faible volume, l'oreille perd les graves et les aigus : cette courbe les ramène.",
        bands: [
            (100.0, 6.0, S),
            (250.0, 1.0, 0.8),
            (800.0, 0.0, 1.0),
            (2500.0, 0.0, 1.0),
            (5000.0, 0.0, 1.0),
            (9000.0, 3.0, S),
        ],
    },
];

impl MusicPreset {
    pub fn bands(&self) -> [BandSettings; NB_BANDS] {
        let mut b = default_bands();
        for (band, (freq, gain_db, q)) in b[1..7].iter_mut().zip(self.bands) {
            band.freq = freq;
            band.gain_db = gain_db;
            band.q = q;
        }
        b
    }
}

/// Point le plus haut de la courbe entre 20 Hz et 20 kHz (dB, jamais sous 0) : c'est de ça
/// qu'il faut baisser le volume pour que l'égaliseur ne fasse pas saturer la sortie.
pub fn peak_boost_db(bands: &[BandSettings; NB_BANDS], sample_rate: f32) -> f32 {
    let coeffs = bands.map(|b| Coeffs::design(&b, sample_rate));
    // 1/24 d'octave, plus le centre de chaque bande (pour les filtres très étroits).
    let grid = (0..=240).map(|k| 20.0 * 1000f32.powf(k as f32 / 240.0));
    grid.chain(bands.iter().map(|b| b.freq))
        .map(|f| coeffs.iter().map(|c| c.magnitude_db(f, sample_rate)).sum())
        .fold(0.0, f32::max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::biquad::Biquad;

    /// `cargo test -p mixeur music -- --nocapture` affiche les courbes.
    #[test]
    fn music_curves_stay_gentle() {
        let freqs = [30.0, 60.0, 120.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 8000.0, 14000.0];
        println!("{:<20}{}  max", "", freqs.map(|f| format!("{f:>7}")).concat());
        for p in &MUSIC {
            let b = p.bands();
            let c = b.map(|b| Coeffs::design(&b, 48_000.0));
            let at = |f: f32| c.iter().map(|c| c.magnitude_db(f, 48_000.0)).sum::<f32>();
            let max = peak_boost_db(&b, 48_000.0);
            println!("{:<20}{}  {max:.1}", p.name, freqs.map(|f| format!("{:>7.1}", at(f))).concat());
            // Les médiums (là où sont les voix) ne bougent presque pas.
            assert!(at(1000.0).abs() < 1.5, "{} : médiums", p.name);
            assert!(max < 7.5, "{} : boost {max}", p.name);
        }
    }

    #[test]
    fn music_presets_are_all_different() {
        for (i, a) in MUSIC.iter().enumerate() {
            assert!(a.bands() != default_bands());
            assert!(MUSIC[i + 1..].iter().all(|b| a.bands() != b.bands()));
        }
    }

    /// Un son à pleine échelle, à toutes les fréquences : une fois compensé, rien ne dépasse 0 dB,
    /// aux fréquences d'échantillonnage courantes.
    #[test]
    fn music_presets_never_clip_a_full_scale_tone() {
        for sr in [44_100.0, 48_000.0, 96_000.0] {
            for p in &MUSIC {
                let b = p.bands();
                let trim = 10f32.powf(-peak_boost_db(&b, 48_000.0) / 20.0);
                for k in 0..40 {
                    let f = 20.0 * 900f32.powf(k as f32 / 39.0);
                    let mut chain = b.map(|b| {
                        let mut q = Biquad::default();
                        q.set_coeffs(Coeffs::design(&b, sr));
                        q
                    });
                    let step = std::f64::consts::TAU * f as f64 / sr as f64;
                    let n = (sr * 0.3) as usize;
                    let mut peak = 0f32;
                    for i in 0..n {
                        let x = (step * i as f64).sin() as f32;
                        let y = chain.iter_mut().fold(x, |x, q| q.process(x)) * trim;
                        if i > n / 2 {
                            peak = peak.max(y.abs());
                        }
                    }
                    assert!(peak <= 1.012, "{} à {f:.0} Hz ({sr}) : {peak}", p.name);
                }
            }
        }
    }
}
