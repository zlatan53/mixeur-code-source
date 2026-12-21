//! La chaîne de traitement d'une tranche (entrée ou bus) : EQ 8 bandes → gain → mute.
//! Elle vit dans le thread audio et lit les réglages dans `StripParams`.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::biquad::{Biquad, Coeffs};
use super::params::{NB_BANDS, StripParams};

pub struct Chain {
    params: Arc<StripParams>,
    sample_rate: f32,
    filters: [[Biquad; NB_BANDS]; 2],
    /// Bandes réellement actives : on saute les autres (zéro calcul).
    active: [bool; NB_BANDS],
    seen_version: u64,
    /// Gain linéaire lissé, pour éviter les "clics" quand on bouge le fader.
    gain: f32,
    smoothing: f32,
}

impl Chain {
    pub fn new(params: Arc<StripParams>, sample_rate: f32) -> Self {
        Chain {
            params,
            sample_rate,
            filters: [[Biquad::default(); NB_BANDS]; 2],
            active: [false; NB_BANDS],
            seen_version: 0,
            gain: 0.0,
            // ~5 ms de lissage.
            smoothing: 1.0 - (-1.0 / (0.005 * sample_rate)).exp(),
        }
    }

    fn refresh_coeffs(&mut self) {
        let v = self.params.eq_version();
        if v == self.seen_version {
            return;
        }
        self.seen_version = v;
        let bypass = self.params.eq_bypass.load(Ordering::Relaxed);
        for i in 0..NB_BANDS {
            let band = self.params.band(i);
            let on = !bypass && band.enabled && (band.gain_db != 0.0 || !band.kind.has_gain());
            if on && !self.active[i] {
                // Bande qui se rallume : on repart d'un état propre.
                self.filters[0][i] = Biquad::default();
                self.filters[1][i] = Biquad::default();
            }
            self.active[i] = on;
            if on {
                let c = Coeffs::design(&band, self.sample_rate);
                self.filters[0][i].set_coeffs(c);
                self.filters[1][i].set_coeffs(c);
            }
        }
    }

    /// Traite un bloc de trames stéréo sur place, et met à jour les vumètres.
    pub fn process(&mut self, frames: &mut [[f32; 2]]) {
        self.refresh_coeffs();

        let mut peak_in = [0f32; 2];
        for f in frames.iter() {
            peak_in[0] = peak_in[0].max(f[0].abs());
            peak_in[1] = peak_in[1].max(f[1].abs());
        }

        // Boucle "bande par bande" sur tout le bloc : l'état du filtre reste
        // dans les registres du processeur, c'est nettement plus rapide.
        for ch in 0..2 {
            for (i, f) in self.filters[ch].iter_mut().enumerate() {
                if self.active[i] {
                    for fr in frames.iter_mut() {
                        fr[ch] = f.process(fr[ch]);
                    }
                }
            }
        }

        let target = if self.params.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            10f32.powf(self.params.gain_db.load() / 20.0)
        };
        let mut peak_out = [0f32; 2];
        for fr in frames.iter_mut() {
            self.gain += (target - self.gain) * self.smoothing;
            fr[0] *= self.gain;
            fr[1] *= self.gain;
            peak_out[0] = peak_out[0].max(fr[0].abs());
            peak_out[1] = peak_out[1].max(fr[1].abs());
        }

        for ch in 0..2 {
            self.params.peak_in[ch].store_max(peak_in[ch]);
            self.params.peak_out[ch].store_max(peak_out[ch]);
        }
    }
}
