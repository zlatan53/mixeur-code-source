//! Effets de voix, calculés dans l'APO du micro (donc actifs dans toutes les applis,
//! même Mixeur fermé).
//!
//! Chaîne, sur un signal mono : porte de bruit → voix régulière → hauteur (autotune +
//! transposition) → robot → radio → écho → réverb.
//!
//! Temps réel : tout est alloué dans `VoiceFx::new` (hors traitement), rien ensuite.

use std::f32::consts::PI;

use serde::{Deserialize, Serialize};

use crate::biquad::{BandSettings, Biquad, Coeffs, FilterKind};
use crate::denoise::Denoiser;
use crate::level::Leveler;

// ───────────────────────── réglages ─────────────────────────

/// Gammes de l'autotune : notes autorisées (bit 0 = tonique).
pub const SCALES: [(&str, u16); 4] = [
    ("Chromatique", 0b1111_1111_1111),
    ("Majeure", 0b1010_1011_0101),
    ("Mineure", 0b0101_1010_1101),
    ("Pentatonique", 0b0010_1001_0101),
];
pub const NOTE_NAMES: [&str; 12] = [
    "Do", "Do#", "Ré", "Ré#", "Mi", "Fa", "Fa#", "Sol", "Sol#", "La", "La#", "Si",
];

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    pub gate_on: bool,
    pub gate_db: f32,
    pub pitch_on: bool,
    pub pitch_semitones: f32,
    pub tune_on: bool,
    pub tune_key: u32,
    pub tune_scale: u32,
    /// Temps pour rejoindre la note juste (0 = effet "T-Pain" robotique).
    pub tune_speed_ms: f32,
    /// 0 = pas de correction, 1 = correction complète.
    pub tune_amount: f32,
    pub robot_on: bool,
    pub robot_freq: f32,
    pub radio_on: bool,
    pub radio_drive: f32,
    pub echo_on: bool,
    pub echo_ms: f32,
    pub echo_feedback: f32,
    pub echo_mix: f32,
    pub reverb_on: bool,
    pub reverb_size: f32,
    pub reverb_mix: f32,
    /// Suppression de bruit RNNoise (clavier, ventilo, souffle…).
    pub noise_on: bool,
    /// 0..1 : à quel point on coupe quand tu ne parles pas.
    pub noise_strength: f32,
    /// Voix régulière : remonte les murmures, retient les cris.
    pub level_on: bool,
    /// 0..1 : à quel point on rapproche tout du même niveau.
    pub level_amount: f32,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        VoiceSettings {
            gate_on: false,
            gate_db: -50.0,
            pitch_on: false,
            pitch_semitones: 0.0,
            tune_on: false,
            tune_key: 0,
            tune_scale: 0,
            tune_speed_ms: 20.0,
            tune_amount: 1.0,
            robot_on: false,
            robot_freq: 60.0,
            radio_on: false,
            radio_drive: 0.4,
            echo_on: false,
            echo_ms: 280.0,
            echo_feedback: 0.35,
            echo_mix: 0.35,
            reverb_on: false,
            reverb_size: 0.6,
            reverb_mix: 0.25,
            noise_on: false,
            noise_strength: 0.5,
            level_on: false,
            level_amount: 0.6,
        }
    }
}

/// Nombre de mots de 32 bits pour ranger les réglages dans la mémoire partagée.
/// 32 dont des cases libres à la fin : ajouter un réglage ne change pas la disposition
/// de la mémoire partagée (donc pas besoin de réinstaller l'APO).
pub const VOICE_WORDS: usize = 32;

impl VoiceSettings {
    pub fn any_on(&self) -> bool {
        self.noise_on
            || self.level_on
            || self.gate_on
            || self.pitch_on
            || self.tune_on
            || self.robot_on
            || self.radio_on
            || self.echo_on
            || self.reverb_on
    }

    /// Encodage à plat pour la mémoire partagée (booléens 0/1, flottants en bits).
    pub fn to_words(&self) -> [u32; VOICE_WORDS] {
        let b = |v: bool| v as u32;
        let f = |v: f32| v.to_bits();
        let mut w = [0u32; VOICE_WORDS];
        let used = [
            b(self.gate_on),
            f(self.gate_db),
            b(self.pitch_on),
            f(self.pitch_semitones),
            b(self.tune_on),
            self.tune_key,
            self.tune_scale,
            f(self.tune_speed_ms),
            f(self.tune_amount),
            b(self.robot_on),
            f(self.robot_freq),
            b(self.radio_on),
            f(self.radio_drive),
            b(self.echo_on),
            f(self.echo_ms),
            f(self.echo_feedback),
            f(self.echo_mix),
            b(self.reverb_on),
            f(self.reverb_size),
            f(self.reverb_mix),
            b(self.noise_on),
            f(self.noise_strength),
            b(self.level_on),
            f(self.level_amount),
        ];
        w[..used.len()].copy_from_slice(&used);
        w
    }

    /// Décodage, avec des bornes : la mémoire partagée vient d'un autre processus.
    pub fn from_words(w: &[u32; VOICE_WORDS]) -> Self {
        let b = |i: usize| w[i] != 0;
        let f = |i: usize, lo: f32, hi: f32| {
            let v = f32::from_bits(w[i]);
            if v.is_finite() { v.clamp(lo, hi) } else { lo }
        };
        VoiceSettings {
            gate_on: b(0),
            gate_db: f(1, -90.0, 0.0),
            pitch_on: b(2),
            pitch_semitones: f(3, -12.0, 12.0),
            tune_on: b(4),
            tune_key: w[5] % 12,
            tune_scale: w[6].min(SCALES.len() as u32 - 1),
            tune_speed_ms: f(7, 0.0, 500.0),
            tune_amount: f(8, 0.0, 1.0),
            robot_on: b(9),
            robot_freq: f(10, 10.0, 400.0),
            radio_on: b(11),
            radio_drive: f(12, 0.0, 1.0),
            echo_on: b(13),
            echo_ms: f(14, 20.0, 1000.0),
            echo_feedback: f(15, 0.0, 0.9),
            echo_mix: f(16, 0.0, 1.0),
            reverb_on: b(17),
            reverb_size: f(18, 0.0, 1.0),
            reverb_mix: f(19, 0.0, 1.0),
            noise_on: b(20),
            noise_strength: f(21, 0.0, 1.0),
            level_on: b(22),
            level_amount: f(23, 0.0, 1.0),
        }
    }
}

// ───────────────────────── transposition ─────────────────────────

/// Transposeur à ligne à retard : deux têtes de lecture glissent à la vitesse `ratio`
/// et se relaient en fondu (fenêtres sin² décalées d'une demi-période, somme = 1).
/// Peu coûteux et ~20 ms de latence ; parfait pour de petites corrections (autotune).
struct PitchShifter {
    buf: Vec<f32>,
    mask: usize,
    w: usize,
    phase: f32,
    win: f32,
}

impl PitchShifter {
    fn new(sr: f32) -> Self {
        let win = (0.040 * sr).round();
        let len = ((win as usize) + 8).next_power_of_two();
        PitchShifter {
            buf: vec![0.0; len],
            mask: len - 1,
            w: 0,
            phase: 0.0,
            win,
        }
    }

    #[inline]
    fn read(&self, delay: f32) -> f32 {
        let pos = self.w as f32 - delay;
        let i = pos.floor();
        let t = pos - i;
        let i = i as isize as usize;
        let a = self.buf[i & self.mask];
        let b = self.buf[i.wrapping_add(1) & self.mask];
        a + (b - a) * t
    }

    #[inline]
    fn process(&mut self, x: f32, ratio: f32) -> f32 {
        self.buf[self.w] = x;
        // Le retard diminue quand on monte (la tête lit plus vite que l'écriture).
        self.phase += (1.0 - ratio) / self.win;
        self.phase -= self.phase.floor();
        let p2 = (self.phase + 0.5) % 1.0;
        let d1 = 2.0 + self.phase * self.win;
        let d2 = 2.0 + p2 * self.win;
        let g1 = (PI * self.phase).sin();
        let g1 = g1 * g1;
        let y = g1 * self.read(d1) + (1.0 - g1) * self.read(d2);
        self.w = (self.w + 1) & self.mask;
        y
    }
}

// ───────────────────────── détection de hauteur ─────────────────────────

/// Détecteur de hauteur YIN, sur un signal décimé vers ~12 kHz (la voix chantée reste
/// sous 1 kHz) : une analyse toutes les ~10 ms, quelques millions d'opérations/s.
struct PitchDetector {
    lp: [Biquad; 2],
    decim: usize,
    decim_count: usize,
    sr_d: f32,
    hist: Vec<f32>,
    pos: usize,
    hop: usize,
    since: usize,
    frame: Vec<f32>,
    diff: Vec<f32>,
    tau_min: usize,
    tau_max: usize,
    window: usize,
    /// Dernière hauteur détectée (Hz), 0 si pas de voix voisée.
    f0: f32,
}

impl PitchDetector {
    fn new(sr: f32) -> Self {
        let decim = ((sr / 12_000.0).round() as usize).max(1);
        let sr_d = sr / decim as f32;
        let lp_band = BandSettings {
            enabled: true,
            kind: FilterKind::LowPass,
            freq: 1_500.0,
            gain_db: 0.0,
            q: 0.707,
        };
        let mut lp = [Biquad::default(); 2];
        for f in lp.iter_mut() {
            f.set_coeffs(Coeffs::design(&lp_band, sr));
        }
        let tau_min = (sr_d / 1_000.0) as usize;
        let tau_max = (sr_d / 70.0) as usize;
        let window = (sr_d * 0.030) as usize;
        let len = window + tau_max + 1;
        PitchDetector {
            lp,
            decim,
            decim_count: 0,
            sr_d,
            hist: vec![0.0; len],
            pos: 0,
            hop: (sr_d * 0.010) as usize,
            since: 0,
            frame: vec![0.0; len],
            diff: vec![0.0; tau_max + 1],
            tau_min: tau_min.max(2),
            tau_max,
            window,
            f0: 0.0,
        }
    }

    #[inline]
    fn push(&mut self, x: f32) {
        let y = self.lp[0].process(x);
        let y = self.lp[1].process(y);
        self.decim_count += 1;
        if self.decim_count < self.decim {
            return;
        }
        self.decim_count = 0;
        self.hist[self.pos] = y;
        self.pos = (self.pos + 1) % self.hist.len();
        self.since += 1;
        if self.since >= self.hop {
            self.since = 0;
            self.analyze();
        }
    }

    fn analyze(&mut self) {
        let n = self.hist.len();
        for i in 0..n {
            self.frame[i] = self.hist[(self.pos + i) % n];
        }
        let x = &self.frame;
        let w = self.window;
        // Trop faible : pas de voix.
        let energy: f32 = x[..w].iter().map(|v| v * v).sum::<f32>() / w as f32;
        if energy < 1e-6 {
            self.f0 = 0.0;
            return;
        }
        // Fonction de différence + normalisation cumulative (YIN).
        let mut cum = 0.0f32;
        self.diff[0] = 1.0;
        for tau in 1..=self.tau_max {
            let mut d = 0.0f32;
            for j in 0..w {
                let e = x[j] - x[j + tau];
                d += e * e;
            }
            cum += d;
            self.diff[tau] = if cum > 0.0 { d * tau as f32 / cum } else { 1.0 };
        }
        let mut found = None;
        let mut tau = self.tau_min;
        while tau < self.tau_max {
            if self.diff[tau] < 0.15 {
                while tau + 1 < self.tau_max && self.diff[tau + 1] < self.diff[tau] {
                    tau += 1;
                }
                found = Some(tau);
                break;
            }
            tau += 1;
        }
        self.f0 = match found {
            Some(t) => {
                // Interpolation parabolique autour du minimum.
                let (a, b, c) = (self.diff[t - 1], self.diff[t], self.diff[t + 1]);
                let den = a - 2.0 * b + c;
                let shift = if den.abs() > 1e-9 {
                    0.5 * (a - c) / den
                } else {
                    0.0
                };
                self.sr_d / (t as f32 + shift.clamp(-1.0, 1.0))
            }
            None => 0.0,
        };
    }
}

/// Note autorisée la plus proche (en demi-tons MIDI, fractionnaires en entrée).
pub fn nearest_note(midi: f32, key: u32, scale_mask: u16) -> f32 {
    let base = midi.round() as i32;
    let mut best = base as f32;
    let mut best_d = f32::MAX;
    for n in (base - 6)..=(base + 6) {
        let degree = (n - key as i32).rem_euclid(12);
        if scale_mask & (1 << degree) != 0 {
            let d = (n as f32 - midi).abs();
            if d < best_d {
                best_d = d;
                best = n as f32;
            }
        }
    }
    best
}

// ───────────────────────── réverb (Freeverb, mono) ─────────────────────────

struct Comb {
    buf: Vec<f32>,
    i: usize,
    store: f32,
}
struct Allpass {
    buf: Vec<f32>,
    i: usize,
}

struct Reverb {
    combs: Vec<Comb>,
    allpasses: Vec<Allpass>,
}

impl Reverb {
    fn new(sr: f32) -> Self {
        let scale = sr / 44_100.0;
        let len = |n: usize| ((n as f32 * scale) as usize).max(1);
        Reverb {
            combs: [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617]
                .iter()
                .map(|&n| Comb {
                    buf: vec![0.0; len(n)],
                    i: 0,
                    store: 0.0,
                })
                .collect(),
            allpasses: [556, 441, 341, 225]
                .iter()
                .map(|&n| Allpass {
                    buf: vec![0.0; len(n)],
                    i: 0,
                })
                .collect(),
        }
    }

    #[inline]
    fn process(&mut self, x: f32, size: f32) -> f32 {
        let feedback = 0.70 + 0.28 * size;
        let damp = 0.25;
        let input = x * 0.015;
        let mut out = 0.0;
        for c in self.combs.iter_mut() {
            let y = c.buf[c.i];
            c.store = y * (1.0 - damp) + c.store * damp + 1e-20;
            c.buf[c.i] = input + c.store * feedback;
            c.i = (c.i + 1) % c.buf.len();
            out += y;
        }
        for a in self.allpasses.iter_mut() {
            let b = a.buf[a.i];
            a.buf[a.i] = out + b * 0.5;
            a.i = (a.i + 1) % a.buf.len();
            out = b - out;
        }
        out * 3.0
    }
}

// ───────────────────────── la chaîne ─────────────────────────

pub struct VoiceFx {
    sr: f32,
    s: VoiceSettings,
    gate_env: f32,
    gate_gain: f32,
    shifter: PitchShifter,
    detector: PitchDetector,
    /// Correction d'autotune courante, en demi-tons (lissée).
    tune_semis: f32,
    robot_phase: f32,
    radio: [Biquad; 2],
    echo: Vec<f32>,
    echo_pos: usize,
    reverb: Reverb,
    denoiser: Denoiser,
    leveler: Leveler,
}

impl VoiceFx {
    pub fn new(sr: f32) -> Self {
        let band = |kind, freq| BandSettings {
            enabled: true,
            kind,
            freq,
            gain_db: 0.0,
            q: 0.707,
        };
        let mut radio = [Biquad::default(); 2];
        radio[0].set_coeffs(Coeffs::design(&band(FilterKind::HighPass, 400.0), sr));
        radio[1].set_coeffs(Coeffs::design(&band(FilterKind::LowPass, 3_000.0), sr));
        VoiceFx {
            sr,
            s: VoiceSettings::default(),
            gate_env: 0.0,
            gate_gain: 1.0,
            shifter: PitchShifter::new(sr),
            detector: PitchDetector::new(sr),
            tune_semis: 0.0,
            robot_phase: 0.0,
            radio,
            echo: vec![0.0; sr as usize + 1],
            echo_pos: 0,
            reverb: Reverb::new(sr),
            denoiser: Denoiser::new(sr),
            leveler: Leveler::new(sr),
        }
    }

    pub fn set(&mut self, s: VoiceSettings) {
        if s.level_on && !self.s.level_on {
            self.leveler.reset();
        }
        self.s = s;
    }

    pub fn settings(&self) -> &VoiceSettings {
        &self.s
    }

    /// Dernière hauteur de voix détectée (Hz), 0 si rien (seulement avec l'autotune).
    /// Probabilité que tu sois en train de parler (suppression de bruit active), 0..1.
    pub fn voice_probability(&self) -> f32 {
        self.denoiser.voice_probability()
    }

    pub fn detected_pitch(&self) -> f32 {
        self.detector.f0
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let s = self.s;
        let mut y = x;

        // En premier : les effets travaillent ensuite sur une voix propre.
        if s.noise_on {
            y = self.denoiser.process(y, s.noise_strength);
        }

        if s.gate_on {
            // Suiveur d'enveloppe rapide, puis gain qui s'ouvre en 2 ms et se ferme en 120 ms.
            let a = y.abs();
            self.gate_env += (a - self.gate_env) * if a > self.gate_env { 0.05 } else { 0.0005 };
            let open = self.gate_env > 10f32.powf(s.gate_db / 20.0);
            let (target, t) = if open { (1.0, 0.002) } else { (0.0, 0.120) };
            self.gate_gain += (target - self.gate_gain) * (1.0 / (t * self.sr)).min(1.0);
            y *= self.gate_gain;
        }

        // Après le nettoyage (pour ne pas remonter le bruit), avant les effets.
        if s.level_on {
            y = self.leveler.process(y, s.level_amount);
        }

        if s.pitch_on || s.tune_on {
            let mut semis = if s.pitch_on { s.pitch_semitones } else { 0.0 };
            if s.tune_on {
                self.detector.push(y);
                let f0 = self.detector.f0;
                let wanted = if f0 > 0.0 {
                    let midi = 69.0 + 12.0 * (f0 / 440.0).log2();
                    let mask = SCALES[s.tune_scale as usize % SCALES.len()].1;
                    (nearest_note(midi, s.tune_key, mask) - midi) * s.tune_amount
                } else {
                    // Pas de voix : on relâche doucement la correction.
                    self.tune_semis * 0.999
                };
                let coef = if s.tune_speed_ms <= 0.5 {
                    1.0
                } else {
                    1.0 - (-1.0 / (s.tune_speed_ms * 0.001 * self.sr)).exp()
                };
                self.tune_semis += (wanted - self.tune_semis) * coef;
                semis += self.tune_semis;
            }
            if semis.abs() > 0.001 {
                y = self.shifter.process(y, 2f32.powf(semis / 12.0));
            } else {
                // Garde la ligne à retard à jour pour éviter un raccord quand on repart.
                y = self.shifter.process(y, 1.0);
            }
        }

        if s.robot_on {
            self.robot_phase += s.robot_freq / self.sr;
            self.robot_phase -= self.robot_phase.floor();
            y *= (2.0 * PI * self.robot_phase).sin() * 1.4;
        }

        if s.radio_on {
            y = self.radio[0].process(y);
            y = self.radio[1].process(y);
            let g = 1.0 + s.radio_drive * 12.0;
            y = (g * y).tanh() / g.sqrt() * 1.5;
        }

        if s.echo_on {
            let len = self.echo.len();
            let d = ((s.echo_ms * 0.001 * self.sr) as usize).clamp(1, len - 1);
            let tap = self.echo[(self.echo_pos + len - d) % len];
            self.echo[self.echo_pos] = y + tap * s.echo_feedback + 1e-20;
            self.echo_pos = (self.echo_pos + 1) % len;
            y += tap * s.echo_mix;
        }

        if s.reverb_on {
            let wet = self.reverb.process(y, s.reverb_size);
            y = y * (1.0 - 0.5 * s.reverb_mix) + wet * s.reverb_mix;
        }

        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, sr: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * PI * freq * i as f32 / sr).sin() * 0.3)
            .collect()
    }

    /// Fréquence dominante par comptage des passages à zéro (suffisant pour un sinus).
    fn zero_cross_freq(x: &[f32], sr: f32) -> f32 {
        let crossings = x.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        crossings as f32 * sr / x.len() as f32
    }

    #[test]
    fn words_round_trip() {
        let mut s = VoiceSettings::default();
        s.tune_on = true;
        s.tune_key = 7;
        s.pitch_semitones = -3.5;
        assert_eq!(VoiceSettings::from_words(&s.to_words()), s);
    }

    #[test]
    fn detector_finds_220_hz() {
        let sr = 48_000.0;
        let mut d = PitchDetector::new(sr);
        for x in sine(220.0, sr, 24_000) {
            d.push(x);
        }
        assert!((d.f0 - 220.0).abs() < 2.0, "f0 = {}", d.f0);
    }

    #[test]
    fn pitch_shift_up_an_octave() {
        let sr = 48_000.0;
        let mut fx = VoiceFx::new(sr);
        fx.set(VoiceSettings {
            pitch_on: true,
            pitch_semitones: 12.0,
            ..Default::default()
        });
        let out: Vec<f32> = sine(200.0, sr, 48_000)
            .into_iter()
            .map(|x| fx.process(x))
            .collect();
        let f = zero_cross_freq(&out[9_600..], sr);
        assert!((f - 400.0).abs() < 20.0, "f = {f}");
    }

    #[test]
    fn autotune_pulls_to_the_nearest_note() {
        // 225 Hz est entre La2 (220) et La#2 (233) : en gamme de La mineur, La est la cible.
        let sr = 48_000.0;
        let mut fx = VoiceFx::new(sr);
        fx.set(VoiceSettings {
            tune_on: true,
            tune_key: 9,
            tune_scale: 2,
            tune_speed_ms: 0.0,
            ..Default::default()
        });
        let out: Vec<f32> = sine(225.0, sr, 96_000)
            .into_iter()
            .map(|x| fx.process(x))
            .collect();
        let f = zero_cross_freq(&out[48_000..], sr);
        assert!((f - 220.0).abs() < 2.5, "f = {f}");
    }

    #[test]
    fn nearest_note_respects_scale() {
        // Do majeur : Do# (61) n'existe pas, on tombe sur Do (60) ou Ré (62).
        let maj = SCALES[1].1;
        let n = nearest_note(61.2, 0, maj);
        assert!(n == 62.0 || n == 60.0);
        assert_eq!(nearest_note(64.4, 0, maj), 64.0);
    }

    #[test]
    fn effects_stay_bounded() {
        let sr = 48_000.0;
        let mut fx = VoiceFx::new(sr);
        fx.set(VoiceSettings {
            gate_on: true,
            pitch_on: true,
            pitch_semitones: -7.0,
            tune_on: true,
            robot_on: true,
            radio_on: true,
            echo_on: true,
            echo_feedback: 0.9,
            reverb_on: true,
            reverb_size: 1.0,
            ..Default::default()
        });
        let mut peak = 0f32;
        for x in sine(300.0, sr, 48_000 * 5) {
            let y = fx.process(x);
            assert!(y.is_finite());
            peak = peak.max(y.abs());
        }
        assert!(peak < 8.0, "crête {peak}");
    }
}
