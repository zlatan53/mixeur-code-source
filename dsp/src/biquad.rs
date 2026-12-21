//! Filtres biquad (formules du "Audio EQ Cookbook" de Robert Bristow-Johnson).
//! Chaque bande de l'égaliseur est un biquad : 2 pôles, 2 zéros, 5 coefficients.

use std::f32::consts::PI;

use serde::{Deserialize, Serialize};

/// Petite valeur injectée dans l'état des filtres : sans elle, quand le son s'éteint,
/// l'état décroît vers des nombres "dénormaux" que le processeur traite jusqu'à
/// 100× plus lentement (pics de CPU en plein silence). Inaudible (-400 dB).
const ANTI_DENORMAL: f32 = 1e-20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterKind {
    Peak,
    LowShelf,
    HighShelf,
    HighPass,
    LowPass,
}

impl FilterKind {
    pub const ALL: [FilterKind; 5] = [
        FilterKind::Peak,
        FilterKind::LowShelf,
        FilterKind::HighShelf,
        FilterKind::HighPass,
        FilterKind::LowPass,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FilterKind::Peak => "Cloche",
            FilterKind::LowShelf => "Plateau grave",
            FilterKind::HighShelf => "Plateau aigu",
            FilterKind::HighPass => "Passe-haut",
            FilterKind::LowPass => "Passe-bas",
        }
    }

    /// Les passe-haut / passe-bas n'ont pas de gain réglable.
    pub fn has_gain(self) -> bool {
        !matches!(self, FilterKind::HighPass | FilterKind::LowPass)
    }

    pub fn to_u32(self) -> u32 {
        self as u32
    }

    pub fn from_u32(v: u32) -> Self {
        Self::ALL
            .get(v as usize)
            .copied()
            .unwrap_or(FilterKind::Peak)
    }
}

/// Réglages d'une bande, tels que l'utilisateur les voit.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BandSettings {
    pub enabled: bool,
    pub kind: FilterKind,
    pub freq: f32,
    pub gain_db: f32,
    pub q: f32,
}

/// Coefficients normalisés (a0 = 1).
#[derive(Clone, Copy, Debug)]
pub struct Coeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Coeffs {
    pub const IDENTITY: Coeffs = Coeffs {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    pub fn design(s: &BandSettings, sample_rate: f32) -> Coeffs {
        if !s.enabled {
            return Coeffs::IDENTITY;
        }
        // On garde la fréquence sous Nyquist pour éviter un filtre instable.
        let freq = s.freq.clamp(10.0, sample_rate * 0.49);
        let q = s.q.max(0.05);
        let a = 10f32.powf(s.gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sample_rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let (b0, b1, b2, a0, a1, a2) = match s.kind {
            FilterKind::Peak => (
                1.0 + alpha * a,
                -2.0 * cos,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos,
                1.0 - alpha / a,
            ),
            FilterKind::LowShelf => (
                a * ((a + 1.0) - (a - 1.0) * cos + sqrt_a_alpha),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                a * ((a + 1.0) - (a - 1.0) * cos - sqrt_a_alpha),
                (a + 1.0) + (a - 1.0) * cos + sqrt_a_alpha,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                (a + 1.0) + (a - 1.0) * cos - sqrt_a_alpha,
            ),
            FilterKind::HighShelf => (
                a * ((a + 1.0) + (a - 1.0) * cos + sqrt_a_alpha),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                a * ((a + 1.0) + (a - 1.0) * cos - sqrt_a_alpha),
                (a + 1.0) - (a - 1.0) * cos + sqrt_a_alpha,
                2.0 * ((a - 1.0) - (a + 1.0) * cos),
                (a + 1.0) - (a - 1.0) * cos - sqrt_a_alpha,
            ),
            FilterKind::HighPass => (
                (1.0 + cos) / 2.0,
                -(1.0 + cos),
                (1.0 + cos) / 2.0,
                1.0 + alpha,
                -2.0 * cos,
                1.0 - alpha,
            ),
            FilterKind::LowPass => (
                (1.0 - cos) / 2.0,
                1.0 - cos,
                (1.0 - cos) / 2.0,
                1.0 + alpha,
                -2.0 * cos,
                1.0 - alpha,
            ),
        };

        Coeffs {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    /// Réponse en amplitude (dB) à la fréquence `freq` : sert à dessiner la courbe.
    /// On évalue H(z) = (b0 + b1 z⁻¹ + b2 z⁻²) / (1 + a1 z⁻¹ + a2 z⁻²) sur le cercle unité.
    pub fn magnitude_db(&self, freq: f32, sample_rate: f32) -> f32 {
        let w = 2.0 * PI * freq / sample_rate;
        let (s1, c1) = w.sin_cos();
        let (s2, c2) = (2.0 * w).sin_cos();
        let num_re = self.b0 + self.b1 * c1 + self.b2 * c2;
        let num_im = -(self.b1 * s1 + self.b2 * s2);
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = -(self.a1 * s1 + self.a2 * s2);
        let num = num_re * num_re + num_im * num_im;
        let den = den_re * den_re + den_im * den_im;
        10.0 * (num / den.max(1e-20)).log10()
    }
}

/// Un filtre biquad avec son état, en forme "transposée directe II"
/// (2 variables d'état, bonne précision en f32).
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    c: Coeffs,
    z1: f32,
    z2: f32,
}

impl Default for Biquad {
    fn default() -> Self {
        Biquad {
            c: Coeffs::IDENTITY,
            z1: 0.0,
            z2: 0.0,
        }
    }
}

impl Biquad {
    pub fn set_coeffs(&mut self, c: Coeffs) {
        self.c = c;
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.c.b0 * x + self.z1;
        self.z1 = self.c.b1 * x - self.c.a1 * y + self.z2 + ANTI_DENORMAL;
        self.z2 = self.c.b2 * x - self.c.a2 * y;
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_has_its_gain_at_center_frequency() {
        let s = BandSettings {
            enabled: true,
            kind: FilterKind::Peak,
            freq: 1000.0,
            gain_db: 6.0,
            q: 1.0,
        };
        let c = Coeffs::design(&s, 48000.0);
        assert!((c.magnitude_db(1000.0, 48000.0) - 6.0).abs() < 0.05);
        assert!(c.magnitude_db(50.0, 48000.0).abs() < 0.3);
    }

    #[test]
    fn highpass_cuts_lows() {
        let s = BandSettings {
            enabled: true,
            kind: FilterKind::HighPass,
            freq: 200.0,
            gain_db: 0.0,
            q: 0.707,
        };
        let c = Coeffs::design(&s, 48000.0);
        assert!(c.magnitude_db(20.0, 48000.0) < -30.0);
        assert!(c.magnitude_db(5000.0, 48000.0).abs() < 0.1);
    }
}
