//! Un anneau audio stéréo qui vit dans la mémoire partagée : Mixeur écrit, l'APO lit.
//!
//! C'est par là que passent la soundboard et le son des applis partagées vers le micro.
//!
//! - Un seul écrivain (Mixeur) et un seul lecteur (l'APO) : deux compteurs atomiques suffisent,
//!   aucun verrou (l'APO tourne en temps réel dans audiodg).
//! - Les compteurs comptent les trames depuis toujours et rebouclent (u32) : `write - read`
//!   donne le remplissage même après un rebouclage.
//! - Les échantillons sont stockés comme des `AtomicU32` (bits d'un f32) : deux processus
//!   touchent la même mémoire, on reste dans ce que Rust considère comme défini.
//! - C'est le lecteur qui donne le rythme : Mixeur ne fait que maintenir un peu d'avance
//!   (quelques dizaines de ms). Pas de dérive d'horloge possible de ce côté.

use std::sync::atomic::{AtomicU32, Ordering};

/// Capacité (puissance de 2) : 8192 trames = 170 ms à 48 kHz.
pub const RING_FRAMES: usize = 8192;
const MASK: usize = RING_FRAMES - 1;

#[repr(C)]
pub struct SharedRing {
    /// Trames écrites depuis le début (Mixeur).
    pub write: AtomicU32,
    /// Trames lues depuis le début (APO).
    pub read: AtomicU32,
    data: [[AtomicU32; 2]; RING_FRAMES],
}

impl Default for SharedRing {
    fn default() -> Self {
        // Tout à zéro est un état valide (anneau vide, silence).
        unsafe { std::mem::zeroed() }
    }
}

impl SharedRing {
    /// Trames en attente de lecture.
    pub fn fill(&self) -> usize {
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Acquire);
        (w.wrapping_sub(r) as usize).min(RING_FRAMES)
    }

    /// Écrivain : ajoute des trames (au plus la place libre). Retourne le nombre écrit.
    pub fn push(&self, frames: &[[f32; 2]]) -> usize {
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let used = w.wrapping_sub(r) as usize;
        if used > RING_FRAMES {
            // Compteurs incohérents (l'APO vient de redémarrer) : on repart de sa position.
            self.write.store(r, Ordering::Release);
            return 0;
        }
        let n = frames.len().min(RING_FRAMES - used);
        for (i, f) in frames[..n].iter().enumerate() {
            let slot = &self.data[(w as usize + i) & MASK];
            slot[0].store(f[0].to_bits(), Ordering::Relaxed);
            slot[1].store(f[1].to_bits(), Ordering::Relaxed);
        }
        self.write
            .store(w.wrapping_add(n as u32), Ordering::Release);
        n
    }

    /// Lecteur : **additionne** jusqu'à `frames` trames dans `dst` (entrelacé, `channels`
    /// canaux). Une seule voie : la moyenne gauche/droite. Retourne le nombre de trames lues.
    pub fn mix_into(&self, dst: &mut [f32], channels: usize) -> usize {
        if channels == 0 {
            return 0;
        }
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r) as usize;
        if avail > RING_FRAMES {
            // Mixeur a redémarré avec d'autres compteurs : on se recale sur lui.
            self.read.store(w, Ordering::Release);
            return 0;
        }
        let n = avail.min(dst.len() / channels);
        for i in 0..n {
            let slot = &self.data[(r as usize + i) & MASK];
            let l = f32::from_bits(slot[0].load(Ordering::Relaxed));
            let rr = f32::from_bits(slot[1].load(Ordering::Relaxed));
            let base = i * channels;
            if channels == 1 {
                dst[base] += 0.5 * (l + rr);
            } else {
                dst[base] += l;
                dst[base + 1] += rr;
            }
        }
        self.read.store(r.wrapping_add(n as u32), Ordering::Release);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_then_mix() {
        let ring: Box<SharedRing> = Box::default();
        assert_eq!(ring.push(&[[0.5, -0.5]; 100]), 100);
        assert_eq!(ring.fill(), 100);
        let mut out = vec![0.1f32; 2 * 60];
        assert_eq!(ring.mix_into(&mut out, 2), 60);
        assert!((out[0] - 0.6).abs() < 1e-6 && (out[1] + 0.4).abs() < 1e-6);
        assert_eq!(ring.fill(), 40);
    }

    #[test]
    fn never_overflows_and_survives_wraparound() {
        let ring: Box<SharedRing> = Box::default();
        ring.write.store(u32::MAX - 10, Ordering::Relaxed);
        ring.read.store(u32::MAX - 10, Ordering::Relaxed);
        assert_eq!(ring.push(&vec![[1.0, 1.0]; RING_FRAMES + 50]), RING_FRAMES);
        assert_eq!(ring.push(&[[1.0, 1.0]; 5]), 0);
        let mut out = vec![0.0f32; RING_FRAMES * 2];
        assert_eq!(ring.mix_into(&mut out, 2), RING_FRAMES);
        assert_eq!(ring.fill(), 0);
    }
}
