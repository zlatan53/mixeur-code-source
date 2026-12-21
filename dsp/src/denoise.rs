//! Suppression de bruit par réseau de neurones (RNNoise, via `nnnoiseless`, 100 % Rust).
//!
//! Deux étages :
//!  1. RNNoise atténue tout ce qui n'est pas de la voix (souffle, ventilo, clavier, clics de
//!     souris), bande par bande, même pendant que tu parles ;
//!  2. sa probabilité de voix pilote une porte douce : quand tu ne parles pas, les restes
//!     (claquements de touches) sont baissés de 20 à 45 dB selon l'intensité.
//!
//! RNNoise travaille par trames de 480 échantillons à 48 kHz : on accumule, on traite,
//! on rend — 10 ms de latence. À une autre fréquence, le son passe tel quel.

use nnnoiseless::DenoiseState;

const FRAME: usize = DenoiseState::FRAME_SIZE;
/// RNNoise attend des valeurs "16 bits" (±32768) plutôt que ±1.
const SCALE: f32 = 32768.0;

pub struct Denoiser {
    state: Box<DenoiseState<'static>>,
    input: [f32; FRAME],
    output: [f32; FRAME],
    pos: usize,
    enabled: bool,
    sr: f32,
    /// Probabilité de voix de la dernière trame (0..1).
    vad: f32,
    gate: f32,
    hold: f32,
}

impl Denoiser {
    /// Alloue le modèle (hors temps réel).
    pub fn new(sample_rate: f32) -> Self {
        let mut state = DenoiseState::new();
        // Première trame "à vide" : prépare les tables FFT tout de suite plutôt qu'en plein son.
        let mut out = [0.0; FRAME];
        state.process_frame(&mut out, &[0.0; FRAME]);
        Denoiser {
            state,
            input: [0.0; FRAME],
            output: [0.0; FRAME],
            pos: 0,
            enabled: (sample_rate - 48_000.0).abs() < 1.0,
            sr: sample_rate,
            vad: 0.0,
            gate: 1.0,
            hold: 0.0,
        }
    }

    /// RNNoise ne fonctionne qu'à 48 kHz.
    pub fn supported(&self) -> bool {
        self.enabled
    }

    pub fn voice_probability(&self) -> f32 {
        self.vad
    }

    /// Un échantillon. `strength` (0..1) règle la porte quand tu ne parles pas.
    #[inline]
    pub fn process(&mut self, x: f32, strength: f32) -> f32 {
        if !self.enabled {
            return x;
        }
        self.input[self.pos] = x * SCALE;
        let y = self.output[self.pos] / SCALE;
        self.pos += 1;
        if self.pos == FRAME {
            self.pos = 0;
            let v = self.state.process_frame(&mut self.output, &self.input);
            // Lissée sur ~50 ms : la probabilité brute saute d'une trame à l'autre sur du bruit.
            self.vad += (v - self.vad) * 0.2;
        }

        // Porte pilotée par la détection de voix. La probabilité est calculée sur la trame
        // en cours, avec 10 ms d'avance sur ce qui sort : la porte s'ouvre avant le début du mot.
        let threshold = 0.5 + 0.35 * strength;
        let floor = 10f32.powf(-(20.0 + 25.0 * strength) / 20.0);
        if self.vad >= threshold {
            self.hold = 0.25; // garde ouvert 250 ms après la voix (fins de mots)
        } else {
            self.hold -= 1.0 / self.sr;
        }
        let (target, time) = if self.hold > 0.0 {
            (1.0, 0.004)
        } else {
            (floor, 0.120)
        };
        self.gate += (target - self.gate) * (1.0 / (time * self.sr)).min(1.0);
        y * self.gate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    /// Bruit blanc seul (pas de voix) : fortement atténué.
    #[test]
    fn noise_alone_is_removed() {
        let mut d = Denoiser::new(48_000.0);
        let mut seed = 12345u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
        };
        let input: Vec<f32> = (0..96_000).map(|_| noise() * 0.1).collect();
        let out: Vec<f32> = input.iter().map(|&x| d.process(x, 0.6)).collect();
        let before = rms(&input[48_000..]);
        let after = rms(&out[48_000..]);
        let db = 20.0 * (after / before).log10();
        assert!(db < -20.0, "atténuation insuffisante : {db:.1} dB");
    }

    /// À 44,1 kHz : on ne touche à rien.
    #[test]
    fn passthrough_when_not_48k() {
        let mut d = Denoiser::new(44_100.0);
        assert!(!d.supported());
        assert_eq!(d.process(0.3, 1.0), 0.3);
    }
}
