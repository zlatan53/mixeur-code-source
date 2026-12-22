//! Le traitement fait par l'APO, bloc par bloc, sur un son entrelacé de 1 à 8 canaux.
//! Temps réel : aucune allocation, aucun verrou.
//!
//! EQ → effets de voix (en mono) → gain/mute → + son injecté par Mixeur → vumètres.

use std::sync::atomic::Ordering;

use crate::NB_BANDS;
use crate::biquad::{Biquad, Coeffs};
use crate::shared::SharedBlock;
use crate::voice::VoiceFx;

pub const MAX_CHANNELS: usize = 8;

pub struct Processor {
    filters: [[Biquad; NB_BANDS]; MAX_CHANNELS],
    active: [bool; NB_BANDS],
    seen_version: u32,
    voice: VoiceFx,
    voice_on: bool,
    seen_voice: u32,
    sample_rate: f32,
    gain: f32,
    smoothing: f32,
}

impl Processor {
    /// Alloue (effets de voix) : à appeler hors traitement temps réel.
    pub fn new(sample_rate: f32) -> Self {
        Processor {
            filters: [[Biquad::default(); NB_BANDS]; MAX_CHANNELS],
            active: [false; NB_BANDS],
            seen_version: u32::MAX,
            voice: VoiceFx::new(sample_rate),
            voice_on: false,
            seen_voice: u32::MAX,
            sample_rate,
            gain: 1.0,
            smoothing: 1.0 - (-1.0 / (0.005 * sample_rate)).exp(),
        }
    }

    fn refresh(&mut self, p: &SharedBlock) {
        let vv = p.voice_version.load(Ordering::Acquire);
        if vv != self.seen_voice {
            self.seen_voice = vv;
            let s = p.voice_settings();
            self.voice_on = s.any_on();
            self.voice.set(s);
        }

        let v = p.eq_version.load(Ordering::Acquire);
        if v == self.seen_version {
            return;
        }
        self.seen_version = v;
        let bypass = p.eq_bypass.load(Ordering::Relaxed) != 0;
        for i in 0..NB_BANDS {
            let band = p.band(i);
            let on = !bypass && band.enabled && (band.gain_db != 0.0 || !band.kind.has_gain());
            if on && !self.active[i] {
                for ch in self.filters.iter_mut() {
                    ch[i] = Biquad::default();
                }
            }
            self.active[i] = on;
            if on {
                let c = Coeffs::design(&band, self.sample_rate);
                for ch in self.filters.iter_mut() {
                    ch[i].set_coeffs(c);
                }
            }
        }
    }

    /// Traite `frames` trames de `channels` canaux. `src` et `dst` peuvent être le même
    /// tampon (APO "en place").
    ///
    /// # Safety
    /// `src` et `dst` doivent pointer sur au moins `frames * channels` f32.
    pub unsafe fn process(
        &mut self,
        p: &SharedBlock,
        src: *const f32,
        dst: *mut f32,
        frames: usize,
        channels: usize,
    ) {
        self.refresh(p);
        let channels = channels.max(1);
        let n = frames * channels;
        let dst = unsafe {
            if src as usize != dst as usize {
                std::ptr::copy_nonoverlapping(src, dst, n);
            }
            std::slice::from_raw_parts_mut(dst, n)
        };

        let mut peak_in = [0f32; 2];
        for (k, s) in dst.iter().enumerate() {
            let c = (k % channels).min(1);
            peak_in[c] = peak_in[c].max(s.abs());
        }

        // EQ : bande par bande, canal par canal (l'état du filtre reste dans les registres).
        let eq_channels = channels.min(MAX_CHANNELS);
        for ch in 0..eq_channels {
            for (i, f) in self.filters[ch].iter_mut().enumerate() {
                if self.active[i] {
                    let mut k = ch;
                    while k < n {
                        dst[k] = f.process(dst[k]);
                        k += channels;
                    }
                }
            }
        }

        // Effets de voix : sur la moyenne des canaux, recopiée partout (une voix est mono).
        if self.voice_on {
            let inv = 1.0 / channels as f32;
            for frame in dst.chunks_exact_mut(channels) {
                let mono = frame.iter().sum::<f32>() * inv;
                let y = self.voice.process(mono);
                frame.fill(y);
            }
            p.voice_pitch
                .store(self.voice.detected_pitch().to_bits(), Ordering::Relaxed);
            p.voice_vad
                .store(self.voice.voice_probability().to_bits(), Ordering::Relaxed);
        }

        let target = if p.muted.load(Ordering::Relaxed) != 0 {
            0.0
        } else {
            10f32.powf(p.gain() / 20.0)
        };
        for frame in dst.chunks_exact_mut(channels) {
            self.gain += (target - self.gain) * self.smoothing;
            for s in frame.iter_mut() {
                *s *= self.gain;
            }
        }

        // Soundboard / applis partagées : ajoutés après le mute (couper ta voix ne coupe pas les sons).
        p.inject.mix_into(dst, channels);

        let mut peak_out = [0f32; 2];
        for (k, s) in dst.iter().enumerate() {
            let c = (k % channels).min(1);
            peak_out[c] = peak_out[c].max(s.abs());
        }
        if channels == 1 {
            peak_in[1] = peak_in[0];
            peak_out[1] = peak_out[0];
        }

        for c in 0..2 {
            SharedBlock::store_peak(&p.peak_in[c], peak_in[c]);
            SharedBlock::store_peak(&p.peak_out[c], peak_out[c]);
        }
        p.heartbeat.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::ApoSettings;

    #[test]
    fn flat_settings_are_transparent() {
        let p = SharedBlock::boxed();
        p.init(&ApoSettings::default());
        let mut proc = Processor::new(48_000.0);
        let mut buf: Vec<f32> = (0..960).map(|i| ((i as f32) * 0.01).sin() * 0.5).collect();
        let orig = buf.clone();
        unsafe { proc.process(&p, buf.as_ptr(), buf.as_mut_ptr(), 480, 2) };
        assert!(buf.iter().zip(&orig).all(|(a, b)| (a - b).abs() < 1e-5));
        assert!(p.heartbeat.load(Ordering::Relaxed) == 1);
    }

    #[test]
    fn gain_and_mute_apply() {
        let p = SharedBlock::boxed();
        let mut s = ApoSettings::default();
        s.gain_db = -6.0;
        p.init(&s);
        let mut proc = Processor::new(48_000.0);
        let mut buf = vec![1.0f32; 48_000 * 2];
        unsafe { proc.process(&p, buf.as_ptr(), buf.as_mut_ptr(), 48_000, 2) };
        assert!((buf[buf.len() - 1] - 0.501).abs() < 0.01);

        s.muted = true;
        p.apply(&s);
        let mut buf = vec![1.0f32; 48_000 * 2];
        unsafe { proc.process(&p, buf.as_ptr(), buf.as_mut_ptr(), 48_000, 2) };
        assert!(buf[buf.len() - 1].abs() < 1e-3);
    }

    #[test]
    fn eq_boost_changes_the_sound() {
        let p = SharedBlock::boxed();
        let mut s = ApoSettings::default();
        s.bands[3].gain_db = 12.0; // cloche à 800 Hz
        p.init(&s);
        let mut proc = Processor::new(48_000.0);
        // Sinus à 800 Hz : doit ressortir ~4× plus fort (+12 dB).
        let mut buf: Vec<f32> = (0..48_000)
            .flat_map(|i| {
                let v = (2.0 * std::f32::consts::PI * 800.0 * i as f32 / 48_000.0).sin() * 0.1;
                [v, v]
            })
            .collect();
        unsafe { proc.process(&p, buf.as_ptr(), buf.as_mut_ptr(), 48_000, 2) };
        let peak = buf[48_000..].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((peak - 0.398).abs() < 0.03, "crête {peak}");
    }
}

#[cfg(test)]
mod silence {
    use super::*;
    use crate::shared::ApoSettings;

    /// Du son fort, puis le silence : quel que soit le réglage, la sortie doit retomber à rien.
    /// Un filtre qui continuerait à "sonner" tout seul s'entendrait comme un bip.
    #[test]
    fn nothing_rings_after_the_sound_stops() {
        for band in 0..NB_BANDS {
            for gain in [-18.0, 18.0] {
                for q in [0.1, 0.707, 10.0] {
                    let p = SharedBlock::boxed();
                    let mut s = ApoSettings::default();
                    s.bands[band].enabled = true;
                    s.bands[band].gain_db = gain;
                    s.bands[band].q = q;
                    p.init(&s);
                    let mut proc = Processor::new(48_000.0);
                    let mut x = 1u32;
                    let mut last = 0f32;
                    for k in 0..400 {
                        let mut buf = [0f32; 960];
                        if k < 100 {
                            for v in &mut buf {
                                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                                *v = (x >> 8) as f32 / 8_388_608.0 - 1.0;
                            }
                        }
                        unsafe { proc.process(&p, buf.as_ptr(), buf.as_mut_ptr(), 480, 2) };
                        last = buf.iter().fold(0.0, |m, v| m.max(v.abs()));
                    }
                    assert!(last < 1e-7, "bande {band}, {gain} dB, Q {q} : reste {last:e}");
                }
            }
        }
    }
}
